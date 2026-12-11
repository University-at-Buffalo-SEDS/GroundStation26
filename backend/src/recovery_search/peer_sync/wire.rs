//! The recovery search sync frames on the paired station link
//! (docs/backend/recovery-search.md, "Through an RRLS").
//!
//! ```text
//! "RS\x01" | kind u8 | HEALTH session u32 LE | nonce u64 LE | body | Ed25519 signature
//! ```
//!
//! Signed with the installation's mission key over a domain, the
//! installation id and every byte before the signature, like the other paired
//! documents (`launch_clock_sync`). Only the RRLS sends `SYNC` and only the
//! primary sends `DELTA`; a `DELTA` answers one `SYNC` by its nonce. The body
//! is compact binary (varints, zig-zag deltas, coordinates in 1e-7 degrees):
//! the settings channel carries 256 B/s for every paired document together.
use super::super::{Target, clear::Scope};
use anyhow::{Context, Result, bail, ensure};
use ring::signature::{self, Ed25519KeyPair, KeyPair};

pub(crate) const MAGIC: &[u8; 3] = b"RS\x01";
const DOMAIN: &[u8] = b"gs-recovery-search-sync-v1\0";
/// Largest frame (header, body and signature).
pub(crate) const MAX_WIRE: usize = 1_600;
/// Body bytes a frame aims for (a long target area may exceed it once)...
pub(super) const BODY_BUDGET: usize = 600;
/// ...and while higher traffic keeps the link busy.
pub(super) const BUSY_BODY_BUDGET: usize = 200;
/// Upper bound of one encoded fix inside a group.
pub(super) const FIX_BOUND: usize = 18;
/// A group's own bytes without its metadata.
pub(super) const GROUP_BOUND: usize = 10;
const TARGET_BOUND: usize = 900;
const KIND_SYNC: u8 = 1;
const KIND_DELTA: u8 = 2;
const HEADER: usize = 3 + 1 + 4 + 8;
const SIGNATURE: usize = 64;

pub(crate) fn recognizes(wire: &[u8]) -> bool {
    wire.starts_with(MAGIC)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Meta {
    pub username: String,
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub color: u8,
    pub sharing: bool,
    pub swath_width_m: Option<f64>,
    pub opted_in_ms: Option<i64>,
    pub opted_out_ms: Option<i64>,
    /// RRLS to primary only: the opt-in id its device uploads with.
    pub opt_in_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Fix {
    pub seq: u64,
    pub t_ms: i64,
    pub lat: f64,
    pub lon: f64,
    pub acc_m: Option<f32>,
}

/// One searcher's changes: its metadata (when the reader may not know it)
/// and new fixes. `id` is the searcher's public id bytes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Group {
    pub id: [u8; 6],
    pub meta: Option<Meta>,
    pub fixes: Vec<Fix>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct WireClear {
    /// RRLS: its pending clear id; primary: the clear's change number.
    pub id: u64,
    pub scope: Scope,
    pub before_ms: i64,
    pub at_ms: i64,
    pub by: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Header {
    pub session_id: Option<String>,
    pub active: bool,
    pub started_ms: Option<i64>,
    pub started_by: Option<String>,
    pub stopped_ms: Option<i64>,
    pub stopped_by: Option<String>,
    pub swath_width_m: f64,
    pub cleared_ms: Option<i64>,
    pub cleared_by: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct SyncBody {
    /// Hash of the RRLS's session id (0: none).
    pub search: u32,
    /// Primary change number mirrored up to.
    pub cursor: u64,
    pub groups: Vec<Group>,
    pub clears: Vec<WireClear>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct DeltaBody {
    pub header: Option<Header>,
    /// Some(None): the area was removed.
    pub target: Option<Option<Target>>,
    /// Drop everything mirrored before applying this.
    pub reset: bool,
    pub groups: Vec<Group>,
    pub clears: Vec<WireClear>,
    pub next: u64,
    pub more: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Body {
    Sync(SyncBody),
    Delta(DeltaBody),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Frame {
    pub session: u32,
    pub nonce: u64,
    pub body: Body,
}

// ---------------------------------------------------------------------------
// Encoding

#[derive(Default)]
pub(super) struct Writer(pub Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn var(&mut self, mut v: u64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.0.push(byte);
                return;
            }
            self.0.push(byte | 0x80);
        }
    }
    fn zz(&mut self, v: i64) {
        self.var(((v << 1) ^ (v >> 63)) as u64);
    }
    fn text(&mut self, s: &str) -> Result<()> {
        ensure!(s.len() <= 255, "text too long");
        self.u8(s.len() as u8);
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
    fn opt_text(&mut self, s: Option<&str>) -> Result<()> {
        match s {
            Some(s) => {
                self.u8(1);
                self.text(s)
            }
            None => {
                self.u8(0);
                Ok(())
            }
        }
    }
    fn opt_time(&mut self, t: Option<i64>) {
        match t {
            Some(t) => {
                self.u8(1);
                self.zz(t);
            }
            None => self.u8(0),
        }
    }
    fn width(&mut self, w: Option<f64>) {
        self.var(w.map_or(0, |w| (w * 10.0).round().max(0.0) as u64 + 1));
    }
    pub(super) fn meta(&mut self, m: &Meta) -> Result<()> {
        self.text(&m.username)?;
        self.text(&m.device_id)?;
        self.text(&m.name)?;
        self.text(&m.platform)?;
        self.u8(m.color);
        self.u8(u8::from(m.sharing));
        self.width(m.swath_width_m);
        self.opt_time(m.opted_in_ms);
        self.opt_time(m.opted_out_ms);
        self.opt_text(m.opt_in_id.as_deref())
    }
    fn group(&mut self, g: &Group) -> Result<()> {
        self.0.extend_from_slice(&g.id);
        match &g.meta {
            Some(m) => {
                self.u8(1);
                self.meta(m)?;
            }
            None => self.u8(0),
        }
        self.var(g.fixes.len() as u64);
        let (mut seq, mut t, mut lat, mut lon) = (0i64, 0i64, 0i64, 0i64);
        for f in &g.fixes {
            let (la, lo) = (units(f.lat), units(f.lon));
            self.zz(f.seq as i64 - seq);
            self.zz(f.t_ms - t);
            self.zz(la - lat);
            self.zz(lo - lon);
            self.u8(f.acc_m.map_or(255, |a| a.round().clamp(0.0, 254.0) as u8));
            (seq, t, lat, lon) = (f.seq as i64, f.t_ms, la, lo);
        }
        Ok(())
    }
    pub(super) fn clear(&mut self, c: &WireClear) -> Result<()> {
        self.var(c.id);
        match &c.scope {
            Scope::All => self.u8(0),
            Scope::User(u) => {
                self.u8(1);
                self.text(u)?;
            }
            Scope::Device(k) => {
                self.u8(2);
                self.text(k)?;
            }
        }
        self.zz(c.before_ms);
        self.zz(c.at_ms);
        self.text(&c.by)
    }
    fn header(&mut self, h: &Header) -> Result<()> {
        self.opt_text(h.session_id.as_deref())?;
        self.u8(u8::from(h.active));
        self.opt_time(h.started_ms);
        self.opt_text(h.started_by.as_deref())?;
        self.opt_time(h.stopped_ms);
        self.opt_text(h.stopped_by.as_deref())?;
        self.width(Some(h.swath_width_m));
        self.opt_time(h.cleared_ms);
        self.opt_text(h.cleared_by.as_deref())
    }
    pub(super) fn target(&mut self, t: &Target) -> Result<()> {
        self.var(t.polygon.len() as u64);
        let (mut lat, mut lon) = (0i64, 0i64);
        for p in &t.polygon {
            let (la, lo) = (units(p[0]), units(p[1]));
            self.zz(la - lat);
            self.zz(lo - lon);
            (lat, lon) = (la, lo);
        }
        self.text(&t.source)?;
        self.opt_text(t.label.as_deref())?;
        self.zz(t.set_ms);
        self.text(&t.set_by)
    }
}

fn units(degrees: f64) -> i64 {
    (degrees * 1e7).round() as i64
}

/// Encoded size of a piece (for packing a frame).
pub(super) fn size_of(f: impl FnOnce(&mut Writer) -> Result<()>) -> usize {
    let mut w = Writer::default();
    f(&mut w).map_or(usize::MAX / 4, |()| w.0.len())
}

/// The target area as sent: every other point dropped until it fits.
pub(super) fn fitted_target(target: &Target) -> Target {
    let mut t = target.clone();
    while t.polygon.len() > 3 && size_of(|w| w.target(&t)) > TARGET_BOUND {
        t.polygon = t.polygon.iter().step_by(2).copied().collect();
    }
    t
}

fn encode_body(body: &Body) -> Result<(u8, Vec<u8>)> {
    let mut w = Writer::default();
    let kind = match body {
        Body::Sync(s) => {
            w.var(u64::from(s.search));
            w.var(s.cursor);
            w.var(s.groups.len() as u64);
            for g in &s.groups {
                w.group(g)?;
            }
            w.var(s.clears.len() as u64);
            for c in &s.clears {
                w.clear(c)?;
            }
            KIND_SYNC
        }
        Body::Delta(d) => {
            let flags = u8::from(d.header.is_some())
                | u8::from(d.target.is_some()) << 1
                | u8::from(matches!(d.target, Some(Some(_)))) << 2
                | u8::from(d.reset) << 3
                | u8::from(d.more) << 4;
            w.u8(flags);
            if let Some(h) = &d.header {
                w.header(h)?;
            }
            if let Some(Some(t)) = &d.target {
                w.target(t)?;
            }
            w.var(d.groups.len() as u64);
            for g in &d.groups {
                w.group(g)?;
            }
            w.var(d.clears.len() as u64);
            for c in &d.clears {
                w.clear(c)?;
            }
            w.var(d.next);
            KIND_DELTA
        }
    };
    Ok((kind, w.0))
}

fn signed(installation: &str, unsigned: &[u8]) -> Vec<u8> {
    [DOMAIN, installation.as_bytes(), &[0], unsigned].concat()
}

pub(super) fn seal(key: &Ed25519KeyPair, installation: &str, frame: &Frame) -> Result<Vec<u8>> {
    let (kind, body) = encode_body(&frame.body)?;
    let mut wire = MAGIC.to_vec();
    wire.push(kind);
    wire.extend_from_slice(&frame.session.to_le_bytes());
    wire.extend_from_slice(&frame.nonce.to_le_bytes());
    wire.extend_from_slice(&body);
    let signature = key.sign(&signed(installation, &wire));
    wire.extend_from_slice(signature.as_ref());
    ensure!(wire.len() <= MAX_WIRE, "Oversized recovery search frame");
    Ok(wire)
}

pub(super) fn open(key: &Ed25519KeyPair, installation: &str, wire: &[u8]) -> Result<Frame> {
    ensure!(
        wire.len() <= MAX_WIRE && wire.len() >= HEADER + SIGNATURE && recognizes(wire),
        "Not a recovery search frame"
    );
    let end = wire.len() - SIGNATURE;
    signature::UnparsedPublicKey::new(&signature::ED25519, key.public_key().as_ref())
        .verify(&signed(installation, &wire[..end]), &wire[end..])
        .map_err(|_| anyhow::anyhow!("Invalid recovery search signature"))?;
    let session = u32::from_le_bytes(wire[4..8].try_into()?);
    let nonce = u64::from_le_bytes(wire[8..16].try_into()?);
    let mut r = Reader(&wire[HEADER..end]);
    let body = match wire[3] {
        KIND_SYNC => {
            let search = u32::try_from(r.var()?).context("search")?;
            let cursor = r.var()?;
            let groups = r.list(|r| r.group())?;
            let clears = r.list(|r| r.clear())?;
            Body::Sync(SyncBody {
                search,
                cursor,
                groups,
                clears,
            })
        }
        KIND_DELTA => {
            let flags = r.u8()?;
            let header = (flags & 1 != 0).then(|| r.header()).transpose()?;
            let target = match (flags & 2 != 0, flags & 4 != 0) {
                (false, _) => None,
                (true, false) => Some(None),
                (true, true) => Some(Some(r.target()?)),
            };
            let groups = r.list(|r| r.group())?;
            let clears = r.list(|r| r.clear())?;
            let next = r.var()?;
            Body::Delta(DeltaBody {
                header,
                target,
                reset: flags & 8 != 0,
                groups,
                clears,
                next,
                more: flags & 16 != 0,
            })
        }
        other => bail!("Unknown recovery search frame kind {other}"),
    };
    ensure!(r.0.is_empty(), "Trailing bytes in recovery search frame");
    Ok(Frame {
        session,
        nonce,
        body,
    })
}

// ---------------------------------------------------------------------------
// Decoding

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        ensure!(self.0.len() >= n, "Truncated recovery search frame");
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn var(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        bail!("Overlong varint")
    }
    fn zz(&mut self) -> Result<i64> {
        let u = self.var()?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }
    fn text(&mut self) -> Result<String> {
        let n = usize::from(self.u8()?);
        let s = std::str::from_utf8(self.take(n)?)?;
        ensure!(!s.chars().any(char::is_control), "Control characters");
        Ok(s.to_owned())
    }
    fn opt_text(&mut self) -> Result<Option<String>> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.text().map(Some),
            _ => bail!("Bad option"),
        }
    }
    fn opt_time(&mut self) -> Result<Option<i64>> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.zz().map(Some),
            _ => bail!("Bad option"),
        }
    }
    fn width(&mut self) -> Result<Option<f64>> {
        let v = self.var()?;
        Ok((v != 0).then(|| (v - 1) as f64 / 10.0))
    }
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.var()?;
        ensure!(n as usize <= self.0.len(), "Bad list length");
        (0..n).map(|_| item(self)).collect()
    }
    fn meta(&mut self) -> Result<Meta> {
        Ok(Meta {
            username: self.text()?,
            device_id: self.text()?,
            name: self.text()?,
            platform: self.text()?,
            color: self.u8()?,
            sharing: self.u8()? != 0,
            swath_width_m: self.width()?,
            opted_in_ms: self.opt_time()?,
            opted_out_ms: self.opt_time()?,
            opt_in_id: self.opt_text()?,
        })
    }
    fn group(&mut self) -> Result<Group> {
        let id: [u8; 6] = self.take(6)?.try_into()?;
        let meta = match self.u8()? {
            0 => None,
            1 => Some(self.meta()?),
            _ => bail!("Bad option"),
        };
        let (mut seq, mut t, mut lat, mut lon) = (0i64, 0i64, 0i64, 0i64);
        let fixes = self.list(|r| {
            seq = seq.wrapping_add(r.zz()?);
            t = t.wrapping_add(r.zz()?);
            lat = lat.wrapping_add(r.zz()?);
            lon = lon.wrapping_add(r.zz()?);
            let acc = r.u8()?;
            ensure!(seq >= 0, "Negative sequence number");
            Ok(Fix {
                seq: seq as u64,
                t_ms: t,
                lat: lat as f64 / 1e7,
                lon: lon as f64 / 1e7,
                acc_m: (acc != 255).then_some(f32::from(acc)),
            })
        })?;
        Ok(Group { id, meta, fixes })
    }
    fn clear(&mut self) -> Result<WireClear> {
        let id = self.var()?;
        let scope = match self.u8()? {
            0 => Scope::All,
            1 => Scope::User(self.text()?),
            2 => Scope::Device(self.text()?),
            _ => bail!("Bad clear scope"),
        };
        Ok(WireClear {
            id,
            scope,
            before_ms: self.zz()?,
            at_ms: self.zz()?,
            by: self.text()?,
        })
    }
    fn header(&mut self) -> Result<Header> {
        Ok(Header {
            session_id: self.opt_text()?,
            active: self.u8()? != 0,
            started_ms: self.opt_time()?,
            started_by: self.opt_text()?,
            stopped_ms: self.opt_time()?,
            stopped_by: self.opt_text()?,
            swath_width_m: self.width()?.context("swath")?,
            cleared_ms: self.opt_time()?,
            cleared_by: self.opt_text()?,
        })
    }
    fn target(&mut self) -> Result<Target> {
        let (mut lat, mut lon) = (0i64, 0i64);
        let polygon = self.list(|r| {
            lat = lat.wrapping_add(r.zz()?);
            lon = lon.wrapping_add(r.zz()?);
            Ok([lat as f64 / 1e7, lon as f64 / 1e7])
        })?;
        Ok(Target {
            polygon,
            source: self.text()?,
            label: self.opt_text()?,
            set_ms: self.zz()?,
            set_by: self.text()?,
        })
    }
}
