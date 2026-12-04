//! Pairing a primary GroundStation and an RRLS from the UI over their radio link.
//!
//! The result is the same pair of installation bundles `tools/pair_stations.py`
//! writes: one shared 32-byte Ed25519 seed and installation id, a
//! `pairing.json` per station naming the other as its single peer.
//!
//! The primary's administrator opens a window and is shown a one-time code
//! (`code.rs`: 40 bits, five minutes, one successful use, at most
//! `MAX_ATTEMPTS` tries). The RRLS's administrator types it in. The RRLS asks
//! and the primary answers, on the existing settings channel:
//!
//! ```text
//! RRLS -> primary  HELLO   nonce, X25519 key masked under the code, RRLS URL
//! primary -> RRLS  KEY     masked X25519 key, primary URL,
//!                          seed + installation id sealed under the agreed key
//! RRLS -> primary  CONFIRM signature by the new identity over the transcript
//! primary -> RRLS  DONE    signature by the new identity over the transcript
//! ```
//!
//! This is an encrypted key exchange (EKE, a PAKE): each ephemeral public key
//! travels XORed with a mask hashed from the code, the nonce and the sender's
//! role, and the session key is HKDF(transcript; X25519 secret || code). A
//! station that unmasks with the wrong code agrees on an unrelated point, so
//! the sealed bundle does not open and nothing is saved. A relay that does not
//! know the code cannot check guesses offline: testing a candidate needs the
//! X25519 product of an honest station's secret with a point whose discrete
//! log nobody knows (computational Diffie-Hellman). Its only test is one
//! candidate per attempt, built into its own masked key, and the primary
//! answers at most `MAX_ATTEMPTS` HELLOs per code. Unmasking also reveals
//! whether a candidate yields a curve or a twist point, at most one bit per
//! honest masked key the relay sees (a handful per code). The bound is about
//! `MAX_ATTEMPTS / 2^(40 - observed keys)`; see docs/backend/rrls.md.
//!
//! Nothing is written until the RRLS has opened the bundle: the primary saves
//! only on a CONFIRM signed by the identity it just sealed, and the RRLS saves
//! on the primary's signed DONE.
use super::code::Code;
use ring::{aead, agreement, digest, hkdf, rand::SecureRandom, signature, signature::KeyPair};

pub(crate) const MAGIC: &[u8; 3] = b"SP\x02";
/// The retired compare-the-codes exchange. Its frames are still taken out of
/// the radio inbox (so they never reach the settings worker), then ignored.
const LEGACY_MAGIC: &[u8; 3] = b"SP\x01";
const HELLO: u8 = 1;
const KEY: u8 = 2;
const CONFIRM: u8 = 5;
const DONE: u8 = 6;
const ABORT: u8 = 7;
const CONFIRM_DOMAIN: &[u8] = b"GS26PAIR2-confirm";
const DONE_DOMAIN: &[u8] = b"GS26PAIR2-done";
pub(crate) const MAX_URL: usize = 128;
/// A code is valid this long from Start.
pub(crate) const WINDOW_MS: u64 = 300_000;
/// The RRLS gives up on an entered code after this long without an answer.
pub(crate) const JOIN_MS: u64 = 90_000;
/// The RRLS repeats its current request this often until answered.
pub(crate) const RESEND_MS: u64 = 2_000;
/// RRLS attempts (distinct HELLOs) one code allows; then it is void.
pub(crate) const MAX_ATTEMPTS: usize = 3;
const INSTALLATION_LEN: usize = 36;
const BUNDLE_PLAIN: usize = 32 + INSTALLATION_LEN;
const TAG: usize = 16;
const SIGNATURE: usize = 64;

pub(crate) fn recognizes(wire: &[u8]) -> bool {
    wire.len() > MAGIC.len() && (wire.starts_with(MAGIC) || wire.starts_with(LEGACY_MAGIC))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Primary,
    Rrls,
}
impl Side {
    pub(crate) fn station_id(self) -> &'static str {
        match self {
            Side::Primary => "primary",
            Side::Rrls => "rrls",
        }
    }
    pub(crate) fn peer(self) -> Side {
        match self {
            Side::Primary => Side::Rrls,
            Side::Rrls => Side::Primary,
        }
    }
}

/// Normalise an HTTP(S) origin the same way `pair_stations.py` does.
pub(crate) fn origin(value: &str) -> Result<String, String> {
    let bad = || "use an HTTP(S) origin, without credentials, path or query".to_string();
    let value = value.trim();
    let (scheme, rest) = value.split_once("://").ok_or_else(bad)?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return Err(bad()),
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@', ' ', '\\'])
        || authority.chars().any(|c| c.is_control())
    {
        return Err(bad());
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']').ok_or_else(bad)?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or_else(bad)?),
        };
        (format!("[{}]", host.to_ascii_lowercase()), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_ascii_lowercase(), Some(port)),
            None => (authority.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() || host == "[]" || host.contains(':') && !host.starts_with('[') {
        return Err(bad());
    }
    let port = match port {
        None => default_port,
        Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(bad)?,
    };
    let out = if port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    if out.len() > MAX_URL {
        return Err("origin is too long".into());
    }
    Ok(out)
}
/// This station's web origin scheme/port, from GS_HTTPS_BIND_ADDRESS (443
/// default). With HTTPS off the plain HTTP server on 3000 is the reachable one.
fn local_scheme_port() -> (&'static str, u16) {
    match std::env::var("GS_HTTPS_BIND_ADDRESS").ok().as_deref() {
        Some("off") => ("http", 3000),
        Some(addr) => (
            "https",
            addr.parse::<std::net::SocketAddr>()
                .map_or(443, |a| a.port()),
        ),
        None => ("https", 443),
    }
}
/// The URL this station advertises in the exchange when the operator gives
/// none: GS_STATION_PUBLIC_URL if set, otherwise the LAN address of the
/// interface that routes off-host, with this station's web port. Empty when
/// neither is known: pairing then completes without a URL, and the peer is
/// found later through LAN station discovery. URLs are hints for reaching
/// the peer; they are bound into the transcript and the confirmed code, and
/// never grant trust on their own.
pub(crate) fn advertised_origin() -> String {
    if let Some(url) = std::env::var("GS_STATION_PUBLIC_URL")
        .ok()
        .and_then(|url| origin(&url).ok())
    {
        return url;
    }
    // No packet is sent: connect() on UDP only selects the outgoing interface.
    let ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("192.0.2.1:9")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip())
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
    ip.map_or_else(String::new, |ip| lan_origin(ip, local_scheme_port()))
}
fn lan_origin(ip: std::net::IpAddr, (scheme, port): (&str, u16)) -> String {
    let host = match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    origin(&format!("{scheme}://{host}:{port}")).unwrap_or_default()
}
pub(crate) fn scheme_port(origin: &str) -> (String, u16) {
    if origin.is_empty() {
        let (scheme, port) = local_scheme_port();
        return (scheme.into(), port);
    }
    let (scheme, rest) = origin.split_once("://").unwrap_or(("https", origin));
    let default = if scheme == "http" { 80 } else { 443 };
    let port = match rest.strip_prefix('[') {
        Some(inner) => inner.split_once("]:").map(|(_, p)| p),
        None => rest.rsplit_once(':').map(|(_, p)| p),
    };
    (
        scheme.into(),
        port.and_then(|p| p.parse().ok()).unwrap_or(default),
    )
}

/// The persisted outcome, in the `pair_stations.py` format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bundle {
    pub side: Side,
    pub seed: [u8; 32],
    pub installation_id: String,
    pub own_url: String,
    pub peer_url: String,
}
impl Bundle {
    pub(crate) fn pairing_json(&self) -> serde_json::Value {
        let (scheme, port) = scheme_port(&self.own_url);
        let peer = self.side.peer().station_id();
        serde_json::json!({
            "version": 1,
            "installation_id": self.installation_id,
            "station_id": self.side.station_id(),
            "signing_seed_file": "identity.seed",
            "scheme": scheme,
            "port": port,
            // Peer URLs are optional hints; LAN discovery finds the peer
            // when none was exchanged.
            "peers": [{"id": peer, "role": peer,
                "urls": if self.peer_url.is_empty() { Vec::new() } else { vec![self.peer_url.clone()] }}],
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// Primary: a code is shown and the RRLS may use it.
    ShowCode,
    /// RRLS: the entered code is being used with the primary.
    Joining,
    /// The bundle was saved on this station.
    Saved,
    Failed,
}

/// What the pairing page shows. `code` is a secret: only administrators get
/// it (see `manage.rs`), and it is never logged.
#[derive(Clone, serde::Serialize)]
pub(crate) struct View {
    pub phase: Phase,
    /// Primary only, while the code can still be used.
    pub code: Option<String>,
    pub expires_in_ms: u64,
    /// Primary only: RRLS attempts the code still allows.
    pub attempts_left: Option<u8>,
    pub peer_url: Option<String>,
    pub message: String,
}

fn xor(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    std::array::from_fn(|i| a[i] ^ b[i])
}
/// The one-time pad over a public key: H(role, nonce, code), top bit clear
/// so the masked value has the same shape as an X25519 public key.
fn mask(side: Side, nonce: &[u8; 16], code: &Code) -> [u8; 32] {
    let mut c = digest::Context::new(&digest::SHA256);
    c.update(b"GS26PAIR2-mask");
    c.update(side.station_id().as_bytes());
    c.update(nonce);
    c.update(code.canonical());
    let mut out: [u8; 32] = c.finish().as_ref().try_into().unwrap();
    out[31] &= 0x7f;
    out
}
struct Transcript<'a> {
    nonce: &'a [u8; 16],
    rrls_masked: &'a [u8; 32],
    rrls_url: &'a str,
    primary_masked: &'a [u8; 32],
    primary_url: &'a str,
    rrls_public: &'a [u8; 32],
    primary_public: &'a [u8; 32],
}
impl Transcript<'_> {
    fn hash(&self) -> [u8; 32] {
        let mut c = digest::Context::new(&digest::SHA256);
        c.update(b"GS26PAIR2-transcript");
        c.update(self.nonce);
        c.update(self.rrls_masked);
        c.update(&[self.rrls_url.len() as u8]);
        c.update(self.rrls_url.as_bytes());
        c.update(self.primary_masked);
        c.update(&[self.primary_url.len() as u8]);
        c.update(self.primary_url.as_bytes());
        c.update(self.rrls_public);
        c.update(self.primary_public);
        c.finish().as_ref().try_into().unwrap()
    }
}
/// HKDF(salt = transcript, secret = X25519 output || code).
fn derive(shared: &[u8], code: &Code, transcript: &[u8; 32]) -> [u8; 32] {
    struct Len(usize);
    impl hkdf::KeyType for Len {
        fn len(&self) -> usize {
            self.0
        }
    }
    let mut secret = shared.to_vec();
    secret.extend_from_slice(code.canonical());
    let mut key = [0u8; 32];
    hkdf::Salt::new(hkdf::HKDF_SHA256, transcript)
        .extract(&secret)
        .expand(&[b"GS26PAIR2-key"], Len(key.len()))
        .expect("fixed HKDF length")
        .fill(&mut key)
        .expect("fixed HKDF length");
    secret.fill(0);
    key
}
fn seal(key: &[u8; 32], aad: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).expect("fixed key length"),
    );
    let mut out = plain.to_vec();
    // Each key is derived from a fresh agreement and seals exactly one message.
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key([0; 12]),
        aead::Aad::from(aad),
        &mut out,
    )
    .expect("bounded plaintext");
    out
}
fn open(key: &[u8; 32], aad: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).ok()?);
    let mut buf = sealed.to_vec();
    let plain = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key([0; 12]),
            aead::Aad::from(aad),
            &mut buf,
        )
        .ok()?;
    Some(plain.to_vec())
}
fn sign(seed: &[u8; 32], domain: &[u8], transcript: &[u8; 32]) -> [u8; 64] {
    let key = signature::Ed25519KeyPair::from_seed_unchecked(seed).expect("32-byte seed");
    let mut message = domain.to_vec();
    message.extend_from_slice(transcript);
    key.sign(&message).as_ref().try_into().unwrap()
}
fn verify(seed: &[u8; 32], domain: &[u8], transcript: &[u8; 32], sig: &[u8]) -> bool {
    let key = signature::Ed25519KeyPair::from_seed_unchecked(seed).expect("32-byte seed");
    let mut message = domain.to_vec();
    message.extend_from_slice(transcript);
    signature::UnparsedPublicKey::new(&signature::ED25519, key.public_key().as_ref())
        .verify(&message, sig)
        .is_ok()
}
fn installation_id(bytes: [u8; 16]) -> String {
    let mut b = bytes;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
fn frame(kind: u8, nonce: &[u8; 16], body: &[&[u8]]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(kind);
    out.extend_from_slice(nonce);
    for part in body {
        out.extend_from_slice(part);
    }
    out
}
fn url_field(url: &str) -> Vec<u8> {
    let mut out = vec![url.len() as u8];
    out.extend_from_slice(url.as_bytes());
    out
}
struct Parsed<'a> {
    kind: u8,
    nonce: [u8; 16],
    body: &'a [u8],
}
fn parse(wire: &[u8]) -> Option<Parsed<'_>> {
    if !wire.starts_with(MAGIC) || wire.len() < MAGIC.len() + 1 + 16 || wire.len() > 512 {
        return None;
    }
    Some(Parsed {
        kind: wire[3],
        nonce: wire[4..20].try_into().ok()?,
        body: &wire[20..],
    })
}
/// A masked key and a URL field, then whatever follows.
fn masked_and_url(body: &[u8]) -> Option<([u8; 32], String, &[u8])> {
    let key: [u8; 32] = body.get(..32)?.try_into().ok()?;
    let len = usize::from(*body.get(32)?);
    let url = std::str::from_utf8(body.get(33..33 + len)?).ok()?;
    // An empty URL is allowed: the station did not know a reachable address.
    (url.is_empty() || origin(url).ok()? == url).then(|| (key, url.to_string(), &body[33 + len..]))
}

/// Primary: one RRLS attempt at the code (one HELLO nonce).
struct Attempt {
    nonce: [u8; 16],
    transcript: [u8; 32],
    /// None when the key agreement itself failed.
    bundle: Option<Bundle>,
    reply: Vec<u8>,
    failed: bool,
}
/// Primary: an open window with its code.
struct Offer {
    /// Cleared once used, void or cancelled.
    code: Option<Code>,
    expires: u64,
    own_url: String,
    attempts: Vec<Attempt>,
    saved: Option<usize>,
    phase: Phase,
    message: String,
}
/// RRLS: one attempt with an entered code.
struct Join {
    nonce: [u8; 16],
    expires: u64,
    own_url: String,
    /// Cleared as soon as the primary's answer is checked.
    code: Option<Code>,
    ephemeral: Option<agreement::EphemeralPrivateKey>,
    own_public: [u8; 32],
    own_masked: [u8; 32],
    transcript: Option<[u8; 32]>,
    bundle: Option<Bundle>,
    peer_url: Option<String>,
    request: Option<Vec<u8>>,
    last_sent: Option<u64>,
    phase: Phase,
    message: String,
}
enum State {
    Idle,
    Offer(Offer),
    Join(Join),
}

/// What the worker must do after a step.
#[derive(Default, Debug)]
pub(crate) struct Effects {
    pub send: Vec<Vec<u8>>,
    pub save: Option<Bundle>,
}

pub(crate) struct Exchange {
    side: Side,
    state: State,
    rng: ring::rand::SystemRandom,
}
impl Exchange {
    pub(crate) fn new(side: Side) -> Self {
        Self {
            side,
            state: State::Idle,
            rng: ring::rand::SystemRandom::new(),
        }
    }
    fn window(&self) -> Option<(u64, Phase)> {
        match &self.state {
            State::Idle => None,
            State::Offer(o) => Some((o.expires, o.phase)),
            State::Join(j) => Some((j.expires, j.phase)),
        }
    }
    /// Still exchanging frames. A primary that has saved keeps answering
    /// CONFIRM retries until the window closes, so a lost DONE is repeated.
    pub(crate) fn active(&self, now: u64) -> bool {
        self.window()
            .is_some_and(|(expires, phase)| now < expires && phase != Phase::Failed)
    }
    fn undecided(&self, now: u64) -> bool {
        self.window().is_some_and(|(expires, phase)| {
            now < expires && matches!(phase, Phase::ShowCode | Phase::Joining)
        })
    }
    pub(crate) fn view(&self, now: u64) -> Option<View> {
        let (expires, phase) = self.window()?;
        let expired = now >= expires && matches!(phase, Phase::ShowCode | Phase::Joining);
        let (message, code, attempts_left, peer_url) = match &self.state {
            State::Idle => return None,
            State::Offer(o) => (
                if expired {
                    "The code expired; nothing was saved on this station. Show a new code to try again."
                        .to_string()
                } else {
                    o.message.clone()
                },
                o.code
                    .as_ref()
                    .filter(|_| !expired && o.phase == Phase::ShowCode)
                    .map(Code::display),
                Some(MAX_ATTEMPTS.saturating_sub(o.attempts.len()) as u8),
                o.saved
                    .and_then(|i| o.attempts[i].bundle.as_ref())
                    .map(|b| b.peer_url.clone()),
            ),
            State::Join(j) => (
                if expired {
                    format!(
                        "No answer from the primary within {} s; nothing was saved on this station. Check that the primary shows a code and that this station hears it, then enter the code again.",
                        JOIN_MS / 1000
                    )
                } else {
                    j.message.clone()
                },
                None,
                None,
                j.peer_url.clone(),
            ),
        };
        Some(View {
            phase: if expired { Phase::Failed } else { phase },
            code,
            expires_in_ms: expires.saturating_sub(now),
            attempts_left,
            peer_url: peer_url.filter(|url| !url.is_empty()),
            message,
        })
    }
    fn random<const N: usize>(&self) -> Result<[u8; N], String> {
        let mut out = [0u8; N];
        self.rng
            .fill(&mut out)
            .map_err(|_| "system randomness unavailable".to_string())?;
        Ok(out)
    }
    fn own_origin(own_url: Option<&str>) -> Result<String, String> {
        match own_url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => origin(url),
            None => Ok(advertised_origin()),
        }
    }
    /// Primary: open a window with a fresh one-time code. `own_url` is
    /// optional: without one the station advertises its own address (see
    /// `advertised_origin`), possibly none at all.
    pub(crate) fn start(&mut self, own_url: Option<&str>, now: u64) -> Result<(), String> {
        if self.side != Side::Primary {
            return Err(
                "On the RRLS, enter the code shown on the primary GroundStation instead.".into(),
            );
        }
        let own_url = Self::own_origin(own_url)?;
        let code = Code::generate(&self.rng)?;
        self.offer(code, own_url, now)
    }
    fn offer(&mut self, code: Code, own_url: String, now: u64) -> Result<(), String> {
        if self.undecided(now) {
            return Err("A pairing window is already open; cancel it first.".into());
        }
        self.state = State::Offer(Offer {
            code: Some(code),
            expires: now.saturating_add(WINDOW_MS),
            own_url,
            attempts: Vec::new(),
            saved: None,
            phase: Phase::ShowCode,
            message: format!(
                "Enter this code on the RRLS within {} minutes. It works once.",
                WINDOW_MS / 60_000
            ),
        });
        Ok(())
    }
    /// Test and fixture hook: a window with a known code.
    #[cfg(test)]
    pub(crate) fn start_with_code(&mut self, code: &str, own_url: &str, now: u64) {
        let own_url = if own_url.is_empty() {
            String::new()
        } else {
            origin(own_url).unwrap()
        };
        self.offer(Code::parse(code).unwrap(), own_url, now)
            .unwrap();
    }
    /// RRLS: use the code shown on the primary. Builds the first request.
    pub(crate) fn join(
        &mut self,
        code: &str,
        own_url: Option<&str>,
        now: u64,
    ) -> Result<(), String> {
        if self.side != Side::Rrls {
            return Err(
                "The primary shows the code; enter it on the RRLS. Use Start pairing here.".into(),
            );
        }
        let code = Code::parse(code)?;
        let own_url = Self::own_origin(own_url)?;
        self.join_origin(code, own_url, now)
    }
    fn join_origin(&mut self, code: Code, own_url: String, now: u64) -> Result<(), String> {
        if self.undecided(now) {
            return Err("Pairing is already in progress; cancel it first.".into());
        }
        let nonce = self.random::<16>()?;
        let key = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &self.rng)
            .map_err(|_| "system randomness unavailable".to_string())?;
        let own_public: [u8; 32] = key
            .compute_public_key()
            .map_err(|_| "key generation failed".to_string())?
            .as_ref()
            .try_into()
            .unwrap();
        let own_masked = xor(&own_public, &mask(Side::Rrls, &nonce, &code));
        let request = frame(HELLO, &nonce, &[&own_masked, &url_field(&own_url)]);
        self.state = State::Join(Join {
            nonce,
            expires: now.saturating_add(JOIN_MS),
            own_url,
            code: Some(code),
            ephemeral: Some(key),
            own_public,
            own_masked,
            transcript: None,
            bundle: None,
            peer_url: None,
            request: Some(request),
            last_sent: None,
            phase: Phase::Joining,
            message: "Using the code with the primary over the radio.".into(),
        });
        Ok(())
    }
    /// Close the window. The other station is told, so it stops too; a
    /// cancelled RRLS attempt counts against the primary's code.
    pub(crate) fn cancel(&mut self) -> Effects {
        let mut effects = Effects::default();
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Offer(o) if o.saved.is_none() => {
                effects.send.extend(
                    o.attempts
                        .iter()
                        .filter(|a| !a.failed)
                        .map(|a| frame(ABORT, &a.nonce, &[])),
                );
            }
            State::Join(j) if j.phase == Phase::Joining => {
                effects.send.push(frame(ABORT, &j.nonce, &[]));
            }
            _ => {}
        }
        effects
    }
    /// A save failed after a completed exchange.
    pub(crate) fn save_failed(&mut self, error: &str) {
        let message = format!("Could not save the pairing on this station: {error}");
        match &mut self.state {
            State::Offer(o) => {
                o.phase = Phase::Failed;
                o.code = None;
                o.saved = None;
                o.message = message;
            }
            State::Join(j) => {
                j.phase = Phase::Failed;
                j.request = None;
                j.message = message;
            }
            State::Idle => {}
        }
    }
    /// Periodic work: the RRLS (re)sends its current request.
    pub(crate) fn poll(&mut self, now: u64, link: bool) -> Effects {
        let mut effects = Effects::default();
        let active = self.active(now);
        if let State::Join(j) = &mut self.state
            && active
            && link
            && let Some(request) = &j.request
            && j.last_sent
                .is_none_or(|last| now.saturating_sub(last) >= RESEND_MS)
        {
            effects.send.push(request.clone());
            j.last_sent = Some(now);
        }
        effects
    }
    pub(crate) fn receive(&mut self, wire: &[u8], now: u64) -> Effects {
        let Some(m) = parse(wire) else {
            return Effects::default();
        };
        if !self.active(now) {
            return Effects::default();
        }
        let rng = &self.rng;
        match &mut self.state {
            State::Offer(o) => match m.kind {
                HELLO => o.hello(&m, rng),
                CONFIRM => o.confirm(&m),
                ABORT => o.abort(&m),
                _ => Effects::default(),
            },
            State::Join(j) => j.receive(&m),
            State::Idle => Effects::default(),
        }
    }
}

impl Offer {
    fn hello(&mut self, m: &Parsed<'_>, rng: &ring::rand::SystemRandom) -> Effects {
        let mut effects = Effects::default();
        if let Some(a) = self.attempts.iter().find(|a| a.nonce == m.nonce) {
            // A retried request gets the same answer.
            if !a.failed && !a.reply.is_empty() && self.saved.is_none() {
                effects.send.push(a.reply.clone());
            }
            return effects;
        }
        let (Phase::ShowCode, Some(code)) = (self.phase, self.code.as_ref()) else {
            return effects;
        };
        if self.attempts.len() >= MAX_ATTEMPTS {
            return effects;
        }
        let Some((rrls_masked, rrls_url, rest)) = masked_and_url(m.body) else {
            return effects;
        };
        if !rest.is_empty() {
            return effects;
        }
        let Ok(key) = agreement::EphemeralPrivateKey::generate(&agreement::X25519, rng) else {
            return effects;
        };
        let Ok(public) = key.compute_public_key() else {
            return effects;
        };
        let (mut seed, mut id) = ([0u8; 32], [0u8; 16]);
        if rng.fill(&mut seed).is_err() || rng.fill(&mut id).is_err() {
            return effects;
        }
        // From here this HELLO is one guess at the code and counts.
        let primary_public: [u8; 32] = public.as_ref().try_into().unwrap();
        let rrls_public = xor(&rrls_masked, &mask(Side::Rrls, &m.nonce, code));
        let primary_masked = xor(&primary_public, &mask(Side::Primary, &m.nonce, code));
        let transcript = Transcript {
            nonce: &m.nonce,
            rrls_masked: &rrls_masked,
            rrls_url: &rrls_url,
            primary_masked: &primary_masked,
            primary_url: &self.own_url,
            rrls_public: &rrls_public,
            primary_public: &primary_public,
        }
        .hash();
        let agreed = agreement::agree_ephemeral(
            key,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, rrls_public),
            |shared| derive(shared, code, &transcript),
        );
        let index = self.attempts.len() + 1;
        let Ok(session_key) = agreed else {
            self.attempts.push(Attempt {
                nonce: m.nonce,
                transcript,
                bundle: None,
                reply: Vec::new(),
                failed: true,
            });
            self.note_failure();
            return effects;
        };
        let bundle = Bundle {
            side: Side::Primary,
            seed,
            installation_id: installation_id(id),
            own_url: self.own_url.clone(),
            peer_url: rrls_url,
        };
        let mut plain = seed.to_vec();
        plain.extend_from_slice(bundle.installation_id.as_bytes());
        let sealed = seal(&session_key, &transcript, &plain);
        plain.fill(0);
        let reply = frame(
            KEY,
            &m.nonce,
            &[&primary_masked, &url_field(&self.own_url), &sealed],
        );
        self.attempts.push(Attempt {
            nonce: m.nonce,
            transcript,
            bundle: Some(bundle),
            reply: reply.clone(),
            failed: false,
        });
        self.message = format!(
            "An RRLS is using the code (try {index} of {MAX_ATTEMPTS}). Keep this page open."
        );
        effects.send.push(reply);
        effects
    }
    fn confirm(&mut self, m: &Parsed<'_>) -> Effects {
        let mut effects = Effects::default();
        let Some(index) = self
            .attempts
            .iter()
            .position(|a| a.nonce == m.nonce && !a.failed)
        else {
            return effects;
        };
        let attempt = &self.attempts[index];
        let Some(bundle) = attempt.bundle.as_ref() else {
            return effects;
        };
        if m.body.len() != SIGNATURE
            || !verify(&bundle.seed, CONFIRM_DOMAIN, &attempt.transcript, m.body)
        {
            return effects;
        }
        match self.saved {
            None if self.phase == Phase::ShowCode => {
                self.saved = Some(index);
                self.phase = Phase::Saved;
                self.code = None;
                self.message = "Paired. Restart this station's service to activate it.".into();
                effects.save = Some(bundle.clone());
            }
            // A retried CONFIRM after a lost DONE.
            Some(saved) if saved == index => {}
            _ => return effects,
        }
        effects.send.push(frame(
            DONE,
            &m.nonce,
            &[&sign(&bundle.seed, DONE_DOMAIN, &attempt.transcript)],
        ));
        effects
    }
    fn abort(&mut self, m: &Parsed<'_>) -> Effects {
        if self.phase == Phase::ShowCode
            && let Some(a) = self
                .attempts
                .iter_mut()
                .find(|a| a.nonce == m.nonce && !a.failed)
        {
            a.failed = true;
            self.note_failure();
        }
        Effects::default()
    }
    /// After a failed attempt: the code is void once every allowed attempt failed.
    fn note_failure(&mut self) {
        let left = MAX_ATTEMPTS.saturating_sub(self.attempts.len());
        if left == 0 && self.attempts.iter().all(|a| a.failed) {
            self.phase = Phase::Failed;
            self.code = None;
            self.message = format!(
                "The code was tried {MAX_ATTEMPTS} times without success and can no longer be used; nothing was saved. Show a new code to try again."
            );
        } else {
            self.message = format!(
                "The RRLS could not use the code (wrong code, or the attempt was interrupted). {left} {} left.",
                if left == 1 { "try" } else { "tries" }
            );
        }
    }
}

impl Join {
    fn fail(&mut self, message: &str) {
        self.phase = Phase::Failed;
        self.request = None;
        self.code = None;
        self.ephemeral = None;
        self.message = message.into();
    }
    fn receive(&mut self, m: &Parsed<'_>) -> Effects {
        let mut effects = Effects::default();
        if m.nonce != self.nonce || self.phase != Phase::Joining {
            return effects;
        }
        match m.kind {
            ABORT => self.fail(
                "The primary cancelled pairing or no longer accepts this code; nothing was saved on this station.",
            ),
            KEY if self.bundle.is_none() => {
                let Some((primary_masked, primary_url, sealed)) = masked_and_url(m.body) else {
                    return effects;
                };
                if sealed.len() != BUNDLE_PLAIN + TAG {
                    return effects;
                }
                // The code and key are used once, whatever the outcome.
                let (Some(code), Some(key)) = (self.code.take(), self.ephemeral.take()) else {
                    return effects;
                };
                let primary_public = xor(&primary_masked, &mask(Side::Primary, &self.nonce, &code));
                let transcript = Transcript {
                    nonce: &self.nonce,
                    rrls_masked: &self.own_masked,
                    rrls_url: &self.own_url,
                    primary_masked: &primary_masked,
                    primary_url: &primary_url,
                    rrls_public: &self.own_public,
                    primary_public: &primary_public,
                }
                .hash();
                let opened = agreement::agree_ephemeral(
                    key,
                    &agreement::UnparsedPublicKey::new(&agreement::X25519, primary_public),
                    |shared| derive(shared, &code, &transcript),
                )
                .ok()
                .and_then(|session_key| open(&session_key, &transcript, sealed));
                drop(code);
                let bundle = opened.and_then(|mut plain| {
                    let id = std::str::from_utf8(&plain[32..])
                        .ok()
                        .filter(|id| {
                            id.len() == INSTALLATION_LEN
                                && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                        })
                        .map(str::to_string);
                    let seed: [u8; 32] = plain[..32].try_into().unwrap();
                    plain.fill(0);
                    Some(Bundle {
                        side: Side::Rrls,
                        seed,
                        installation_id: id?,
                        own_url: self.own_url.clone(),
                        peer_url: primary_url.clone(),
                    })
                });
                let Some(bundle) = bundle else {
                    // Tell the primary, so the attempt counts as failed there.
                    effects.send.push(frame(ABORT, &self.nonce, &[]));
                    self.fail(
                        "The primary's answer did not match this code: it was mistyped, has expired or was used up, or another station answered. Nothing was saved. Check the code on the primary and enter it again.",
                    );
                    return effects;
                };
                self.request = Some(frame(
                    CONFIRM,
                    &self.nonce,
                    &[&sign(&bundle.seed, CONFIRM_DOMAIN, &transcript)],
                ));
                self.last_sent = None;
                self.transcript = Some(transcript);
                self.peer_url = Some(primary_url);
                self.bundle = Some(bundle);
                self.message = "Code accepted. Waiting for the primary to save the pairing.".into();
            }
            DONE => {
                let (Some(bundle), Some(transcript)) = (&self.bundle, &self.transcript) else {
                    return effects;
                };
                if m.body.len() == SIGNATURE
                    && verify(&bundle.seed, DONE_DOMAIN, transcript, m.body)
                {
                    effects.save = Some(bundle.clone());
                    self.phase = Phase::Saved;
                    self.request = None;
                    self.message = "Paired. Restart this station's service to activate it.".into();
                }
            }
            _ => {}
        }
        effects
    }
}

#[cfg(test)]
mod radio_tests;
#[cfg(test)]
mod tests;
