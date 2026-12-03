//! Bounded local WebSocket voice chat, with an opt-in RRLS Codec2 radio bridge.
//! Camera/video recording is outside the radio voice path; voice chat is
//! recorded only when the deployment opts in (`voice/recorder.rs`).
use crate::{auth::Permission, state::AppState};
#[path = "voice/floor.rs"]
mod floor;
#[path = "voice/pairing.rs"]
mod pairing;
#[path = "voice/program.rs"]
mod program;
#[path = "voice/recorder.rs"]
pub(crate) mod recorder;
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
        atomic::{AtomicU32, AtomicU64, Ordering},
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
}
#[derive(Default)]
struct BroadcastHistory {
    enabled: bool,
    commentary_enabled: bool,
    generation: u64,
    next: u64,
    frames: VecDeque<AudioFrame>,
}
#[derive(Default)]
pub(crate) struct VoiceHub {
    history: Mutex<BroadcastHistory>,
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
        history.frames.push_back(AudioFrame {
            sequence,
            speaker,
            created: std::time::Instant::now(),
            pcm: pcm.to_vec(),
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
    /// Monotonic server-side release gate. A viewer cannot request a shorter delay.
    pub(crate) async fn audience_batch(&self, after: u64, delay_seconds: u32) -> serde_json::Value {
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
                if age <= delay + Duration::from_millis(250) {
                    frames.push(serde_json::json!({"id":frame.speaker,"pcm":base64::engine::general_purpose::STANDARD.encode(&frame.pcm)}));
                }
            }
        }
        serde_json::json!({"enabled":history.enabled||history.commentary_enabled,"generation":history.generation,"cursor":cursor,"frames":frames})
    }
}

struct Peer {
    name: String,
    /// Stamp of this participant's floor request (`transmitting: true`);
    /// `None` when it is not asking to talk.
    wants_since: Option<u64>,
    /// Stamp of the floor grant: only on-air talkers are forwarded (`floor`).
    on_air_since: Option<u64>,
    /// Application administrator: may override the floor (`floor` rule 4).
    priority: bool,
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
        if !pairing::delivers(speaker, &peer.member(*id), &held) {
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
    let voice_state = Arc::new(VoiceState {
        app,
        hub,
        peers: Mutex::new(BTreeMap::new()),
        next: AtomicU32::new(1),
        claims: AtomicU64::new(1),
        program_slots: Arc::new(tokio::sync::Semaphore::new(4)),
        limits,
    });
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
        Ok(p) => axum::Json(serde_json::json!({"can_transmit":!p.anonymous && p.permissions.allows(Permission::VoiceTransmit),"can_listen":!p.anonymous&&p.permissions.allows(Permission::VoiceTransmit),"can_commentate":!p.anonymous&&p.can_manage_stream(),"max_participants":state.limits.max_participants,"max_talkers":state.limits.max_talkers,"commentary_enabled":state.hub.commentary_enabled().await,"broadcast_enabled":state.hub.enabled().await,"radio":crate::radio_voice::status()})).into_response(),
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
        serde_json::json!({"id":id,"name":p.name,"transmitting":state == FloorState::OnAir,"waiting":state == FloorState::Waiting,"device":if p.watch {"watch"} else {"web"}})}).collect::<Vec<_>>() }),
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

async fn connection(state: Arc<VoiceState>, mut socket: WebSocket) {
    // Authenticate in the first frame: login tokens never appear in URLs or proxy logs.
    let (token, codec) = match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
        Ok(Some(Ok(Message::Text(raw)))) => match serde_json::from_str::<Control>(&raw) {
            Ok(Control::Auth { token, codec }) if !token.is_empty() => (token, codec),
            _ => {
                reject(&mut socket, "Sign in before joining voice").await;
                return;
            }
        },
        _ => return,
    };
    let principal = match state
        .app
        .auth
        .authorize_token(&state.app.auth_db, Some(&token), Permission::ViewData)
        .await
    {
        Ok(p) if !p.anonymous && p.permissions.allows(Permission::VoiceTransmit) => p,
        _ => {
            reject(
                &mut socket,
                "A signed-in account with the voice_transmit permission is required",
            )
            .await;
            return;
        }
    };
    let mut can_transmit = principal.permissions.allows(Permission::VoiceTransmit);
    let mut priority = principal.is_admin();
    let limits = state.limits;
    let watch = crate::auth::is_watch_token(&token);
    let group = crate::auth::voice_device_group(&state.app.auth_db, &token).await;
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
    {
        let mut peers = state.peers.lock().await;
        if peers.len() >= limits.max_participants {
            drop(peers);
            let reason = format!(
                "Voice channel is full ({} participants)",
                limits.max_participants
            );
            reject(&mut socket, &reason).await;
            return;
        }
        let _ = ctl.try_send(text(serde_json::json!({
            "type":"joined","id":id,"sample_rate":16000,"codec":codec,
            "frame_samples":FRAME_SAMPLES,"device":if watch {"watch"} else {"web"},
            "max_participants":limits.max_participants,"max_talkers":limits.max_talkers
        })));
        peers.insert(
            id,
            Peer {
                name: principal
                    .username
                    .clone()
                    .unwrap_or_else(|| "Participant".into()),
                wants_since: None,
                on_air_since: None,
                priority,
                last_voiced: std::time::Instant::now(),
                floor_sent: FloorState::Idle,
                radio_enabled: false,
                codec,
                group,
                watch,
                // A watch takes its group's floor when it joins.
                active_since: watch.then(|| state.claims.fetch_add(1, Ordering::Relaxed)),
                held: false,
                tx,
                ctl,
            },
        );
        rebalance(&mut peers, limits.max_talkers, &state.claims);
    }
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
                        if !can_transmit || me.on_air_since.is_none() || me.held { continue; }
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
                                    if enabled && can_transmit && !peer.held {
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
                                let allowed=enabled && can_transmit && crate::rrls::voice_status().1 && !peers.get(&id).is_some_and(|p|p.held);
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
                priority=current.is_admin();
                {
                    let mut peers = state.peers.lock().await;
                    if let Some(peer) = peers.get_mut(&id) {
                        peer.priority = priority;
                        if !can_transmit {peer.wants_since=None;peer.radio_enabled=false;}
                    }
                    // Frees the slots of quiet talkers for waiters; sends
                    // the roster to everyone only when something changed.
                    rebalance(&mut peers, limits.max_talkers, &state.claims);
                    // Everyone refreshes its own roster once a second (one
                    // message per peer, not one per peer pair).
                    if let Some(peer) = peers.get(&id) {
                        let _ = peer.ctl.try_send(roster_message(&peers));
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
    let mut peers = state.peers.lock().await;
    peers.remove(&id);
    // Leaving releases a phone this watch held and frees a floor slot.
    rebalance(&mut peers, limits.max_talkers, &state.claims);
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
mod tests;
