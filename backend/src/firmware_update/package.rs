//! LaunchCore artifacts the station can send to a board: deltas, application
//! images, bootloader bundles and `.seds` packages (LaunchCore
//! `docs/seds_package.md`, `docs/image_format.md`, `docs/bootloader_update_flow.md`).
//!
//! Every check here is for a clear message before a byte goes out. What
//! protects a board are the signatures on its images and bootloader, which the
//! board checks itself.
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Read;

pub(crate) const IMAGE_MAGIC: u32 = 0x4C43_494D;
pub(crate) const BUNDLE_MAGIC: u32 = 0x4C43_424E;
pub(crate) const DELTA_MAGIC: u32 = 0x4C43_4450;
const IMAGE_HEADER_VERSION: u16 = 1;
const IMAGE_HEADER_STRUCT_SIZE: usize = 164;
const IMAGE_FLAG_SIGNED: u32 = 1 << 2;
const BUNDLE_VERSION: u16 = 1;
pub(crate) const BUNDLE_HEADER_SIZE: usize = 172;
const BOOTLOADER_SIGNATURE_SIZE: u32 = 64;
/// mkbundle.py places every artifact at a multiple of this.
const BUNDLE_ALIGN: usize = 256;
const PACKAGE_FORMAT: u64 = 1;
/// Internal flash of every STM32 LaunchCore supports starts here. A bootloader
/// whose reset vector points elsewhere is linked to run from RAM, which needs
/// the first stage of a two-copy board (LaunchCore docs/two_bootloader_copies.md).
const INTERNAL_FLASH: std::ops::Range<u32> = 0x0800_0000..0x0820_0000;
const MAX_PACKAGE_MEMBERS: usize = 64;
const MAX_EXPANDED_BYTES: usize = 32 * 1024 * 1024;

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0_u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}
fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// A validated `.launchcore.img` application image (header and payload).
#[derive(Debug, Clone)]
pub(crate) struct Image {
    pub(crate) bytes: Vec<u8>,
    pub(crate) version: String,
    pub(crate) slot_base: u32,
    pub(crate) signed: bool,
    sha256: [u8; 32],
}

impl Image {
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.len() < IMAGE_HEADER_STRUCT_SIZE || le32(&bytes, 0) != IMAGE_MAGIC {
            return Err("not a LaunchCore application image".into());
        }
        let header_version = le16(&bytes, 4);
        let header_size = le16(&bytes, 6) as usize;
        let size = le32(&bytes, 8) as usize;
        if header_version != IMAGE_HEADER_VERSION {
            return Err(format!("unsupported image header version {header_version}"));
        }
        if header_size < IMAGE_HEADER_STRUCT_SIZE || size == 0 {
            return Err("the image header is damaged".into());
        }
        if crc32fast::hash(&bytes[..160]) != le32(&bytes, 160) {
            return Err("the image header CRC does not match".into());
        }
        if header_size.checked_add(size) != Some(bytes.len()) {
            return Err("the image is cut short or has extra bytes".into());
        }
        let payload = &bytes[header_size..];
        if crc32fast::hash(payload) != le32(&bytes, 12) {
            return Err("the image payload CRC-32 does not match".into());
        }
        let mut stored = [0_u8; 32];
        stored.copy_from_slice(&bytes[16..48]);
        if sha256(payload) != stored {
            return Err("the image payload SHA-256 does not match".into());
        }
        Ok(Self {
            version: format!(
                "{}.{}.{}",
                le32(&bytes, 48),
                le32(&bytes, 52),
                le32(&bytes, 56)
            ),
            slot_base: le32(&bytes, 68),
            signed: le32(&bytes, 64) & IMAGE_FLAG_SIGNED != 0,
            sha256: stored,
            bytes,
        })
    }
}

/// A validated `.lcbundle` carrying a bootloader (and maybe an application).
#[derive(Debug, Clone)]
pub(crate) struct Bundle {
    pub(crate) bytes: Vec<u8>,
    pub(crate) bootloader_version: u32,
    pub(crate) signed: bool,
    bootloader_offset: usize,
    bootloader_size: usize,
    app_offset: usize,
    app_size: usize,
}

fn range_ok(offset: usize, size: usize, total: usize) -> bool {
    if size == 0 {
        offset == 0
    } else {
        offset >= BUNDLE_HEADER_SIZE && offset <= total && size <= total - offset
    }
}

impl Bundle {
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.len() < BUNDLE_HEADER_SIZE || le32(&bytes, 0) != BUNDLE_MAGIC {
            return Err("not a LaunchCore bundle".into());
        }
        if le16(&bytes, 4) != BUNDLE_VERSION || le16(&bytes, 6) as usize != BUNDLE_HEADER_SIZE {
            return Err("unsupported bundle header".into());
        }
        if crc32fast::hash(&bytes[..168]) != le32(&bytes, 168) {
            return Err("the bundle header CRC does not match".into());
        }
        if le32(&bytes, 8) as usize != bytes.len() {
            return Err("the bundle is cut short or has extra bytes".into());
        }
        let (bootloader_offset, bootloader_size) =
            (le32(&bytes, 12) as usize, le32(&bytes, 16) as usize);
        let (app_offset, app_size) = (le32(&bytes, 128) as usize, le32(&bytes, 132) as usize);
        let signature_size = le32(&bytes, 124);
        if !range_ok(bootloader_offset, bootloader_size, bytes.len())
            || !range_ok(app_offset, app_size, bytes.len())
        {
            return Err("a bundle section lies outside the bundle".into());
        }
        if bootloader_size == 0 {
            return Err("the bundle carries no bootloader".into());
        }
        if signature_size != 0 && signature_size != BOOTLOADER_SIGNATURE_SIZE {
            return Err(format!(
                "bootloader signature size {signature_size} is neither 0 nor {BOOTLOADER_SIGNATURE_SIZE}"
            ));
        }
        let bootloader = &bytes[bootloader_offset..bootloader_offset + bootloader_size];
        if crc32fast::hash(bootloader) != le32(&bytes, 24) {
            return Err("the bootloader CRC-32 does not match".into());
        }
        if sha256(bootloader)[..] != bytes[28..60] {
            return Err("the bootloader SHA-256 does not match".into());
        }
        let bundle = Self {
            bootloader_version: le32(&bytes, 20),
            signed: signature_size != 0,
            bootloader_offset,
            bootloader_size,
            app_offset,
            app_size,
            bytes,
        };
        if let Some(app) = bundle.app()?
            && app.sha256[..] != bundle.bytes[136..168]
        {
            return Err("the bundle's application differs from its header".into());
        }
        Ok(bundle)
    }

    /// The bootloader is linked to run from RAM: only a board with two
    /// bootloader copies (and the first stage that loads one) can take it.
    pub(crate) fn needs_first_stage(&self) -> bool {
        self.bootloader_size >= 8
            && !INTERNAL_FLASH.contains(&le32(&self.bytes, self.bootloader_offset + 4))
    }

    pub(crate) fn app(&self) -> Result<Option<Image>, String> {
        if self.app_size == 0 {
            return Ok(None);
        }
        let app = self.bytes[self.app_offset..self.app_offset + self.app_size].to_vec();
        Image::parse(app)
            .map(Some)
            .map_err(|error| format!("the bundle's application: {error}"))
    }

    /// This bundle's bootloader alone or with `app`. The signature covers the
    /// bootloader (hash, version, size) and the application carries its own,
    /// so signed parts go together without a key.
    pub(crate) fn with_app(&self, app: Option<&Image>) -> Result<Self, String> {
        let end = self.bootloader_offset + self.bootloader_size;
        let mut b = self.bytes[..end].to_vec();
        let (mut app_offset, mut app_size, mut app_sha) = (0_u32, 0_u32, [0_u8; 32]);
        if let Some(app) = app {
            b.resize(end.next_multiple_of(BUNDLE_ALIGN), 0);
            app_offset = u32::try_from(b.len()).map_err(|_| "bundle too large")?;
            app_size = u32::try_from(app.bytes.len()).map_err(|_| "image too large")?;
            app_sha = app.sha256;
            b.extend_from_slice(&app.bytes);
        }
        let total = u32::try_from(b.len()).map_err(|_| "bundle too large")?;
        b[8..12].copy_from_slice(&total.to_le_bytes());
        b[128..132].copy_from_slice(&app_offset.to_le_bytes());
        b[132..136].copy_from_slice(&app_size.to_le_bytes());
        b[136..168].copy_from_slice(&app_sha);
        let crc = crc32fast::hash(&b[..168]);
        b[168..172].copy_from_slice(&crc.to_le_bytes());
        Self::parse(b)
    }
}

/// A validated `.seds` package (format 1): every slot image and maybe a
/// bootloader bundle, each checked against the manifest's SHA-256.
#[derive(Debug, Clone)]
pub(crate) struct Package {
    pub(crate) board: String,
    pub(crate) app_version: Option<String>,
    pub(crate) images: Vec<(String, Image)>,
    pub(crate) bundle: Option<Bundle>,
}

impl Package {
    pub(crate) fn image_for_base(&self, base: u32) -> Option<&Image> {
        self.images
            .iter()
            .map(|(_, image)| image)
            .find(|image| image.slot_base == base)
    }
    pub(crate) fn signed(&self) -> bool {
        self.images.iter().all(|(_, image)| image.signed)
            && self.bundle.as_ref().is_none_or(|bundle| bundle.signed)
    }
}

struct ZipEntry {
    method: u16,
    crc: u32,
    compressed: usize,
    expanded: usize,
    local_offset: usize,
}

/// A bounded, read-only ZIP reader for the package archive: stored and
/// deflated members only, no ZIP64, no encryption.
fn zip_entries(bytes: &[u8]) -> Result<BTreeMap<String, ZipEntry>, String> {
    let damaged = || "the package is not a readable ZIP archive".to_string();
    if bytes.len() < 22 {
        return Err(damaged());
    }
    let lowest = bytes.len().saturating_sub(22 + 0xFFFF);
    let end = (lowest..=bytes.len() - 22)
        .rev()
        .find(|&at| le32(bytes, at) == 0x0605_4B50)
        .ok_or_else(damaged)?;
    let count = le16(bytes, end + 10) as usize;
    let mut at = le32(bytes, end + 16) as usize;
    if count > MAX_PACKAGE_MEMBERS {
        return Err("the package has too many members".into());
    }
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        if at.checked_add(46).is_none_or(|e| e > bytes.len()) || le32(bytes, at) != 0x0201_4B50 {
            return Err(damaged());
        }
        let flags = le16(bytes, at + 8);
        let name_len = le16(bytes, at + 28) as usize;
        let skip = name_len + le16(bytes, at + 30) as usize + le16(bytes, at + 32) as usize;
        let name = bytes
            .get(at + 46..at + 46 + name_len)
            .and_then(|n| std::str::from_utf8(n).ok())
            .ok_or_else(damaged)?
            .to_string();
        let entry = ZipEntry {
            method: le16(bytes, at + 10),
            crc: le32(bytes, at + 16),
            compressed: le32(bytes, at + 20) as usize,
            expanded: le32(bytes, at + 24) as usize,
            local_offset: le32(bytes, at + 42) as usize,
        };
        if flags & 1 != 0 || entry.compressed == u32::MAX as usize {
            return Err("encrypted or ZIP64 package members are not supported".into());
        }
        if entries.insert(name.clone(), entry).is_some() {
            return Err(format!("the package lists {name:?} twice"));
        }
        at += 46 + skip;
    }
    Ok(entries)
}

fn zip_member(
    bytes: &[u8],
    entries: &BTreeMap<String, ZipEntry>,
    name: &str,
    budget: &mut usize,
) -> Result<Vec<u8>, String> {
    let entry = entries
        .get(name)
        .ok_or_else(|| format!("the package has no member {name:?}"))?;
    let damaged = || format!("package member {name:?} is damaged");
    let at = entry.local_offset;
    if at.checked_add(30).is_none_or(|e| e > bytes.len()) || le32(bytes, at) != 0x0403_4B50 {
        return Err(damaged());
    }
    let start = at + 30 + le16(bytes, at + 26) as usize + le16(bytes, at + 28) as usize;
    let body = bytes
        .get(start..start.checked_add(entry.compressed).ok_or_else(damaged)?)
        .ok_or_else(damaged)?;
    if entry.expanded > *budget {
        return Err("the package expands beyond the station's limit".into());
    }
    *budget -= entry.expanded;
    let data = match entry.method {
        0 => body.to_vec(),
        8 => {
            let mut data = Vec::with_capacity(entry.expanded);
            flate2::read::DeflateDecoder::new(body)
                .take(entry.expanded as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|_| damaged())?;
            data
        }
        method => return Err(format!("package member {name:?} uses compression {method}")),
    };
    if data.len() != entry.expanded || crc32fast::hash(&data) != entry.crc {
        return Err(damaged());
    }
    Ok(data)
}

impl Package {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let entries = zip_entries(bytes)?;
        let mut budget = MAX_EXPANDED_BYTES;
        let manifest = zip_member(bytes, &entries, "manifest.json", &mut budget)?;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest)
            .map_err(|error| format!("manifest.json is not valid JSON: {error}"))?;
        let format = manifest.get("format").and_then(|f| f.as_u64());
        if format != Some(PACKAGE_FORMAT) {
            return Err(format!(
                "unsupported package format {}",
                manifest.get("format").unwrap_or(&serde_json::Value::Null)
            ));
        }
        let text = |key: &str| {
            manifest
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let map = |key: &str| -> BTreeMap<String, String> {
            manifest
                .get(key)
                .and_then(|v| v.as_object())
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default()
        };
        let board = text("board").ok_or("the manifest names no board")?;
        let (images_map, bases, hashes) = (map("images"), map("slot_base"), map("sha256"));
        if images_map.is_empty() {
            return Err("the manifest lists no images".into());
        }
        let mut verified = |member: &str| -> Result<Vec<u8>, String> {
            let data = zip_member(bytes, &entries, member, &mut budget)?;
            let want = hashes
                .get(member)
                .ok_or_else(|| format!("the manifest has no SHA-256 for {member:?}"))?;
            if !hex(&sha256(&data)).eq_ignore_ascii_case(want.trim()) {
                return Err(format!("{member} does not match its SHA-256"));
            }
            Ok(data)
        };
        let mut images = Vec::new();
        for (slot, member) in &images_map {
            let image = Image::parse(verified(member)?)
                .map_err(|error| format!("slot {slot} image {member:?}: {error}"))?;
            if let Some(base) = bases.get(slot) {
                let base = parse_u32(base)?;
                if image.slot_base != base {
                    return Err(format!(
                        "slot {slot} image is linked for 0x{:08X}, the manifest says 0x{base:08X}",
                        image.slot_base
                    ));
                }
            }
            images.push((slot.clone(), image));
        }
        let bundle = match text("bootloader_bundle") {
            Some(member) => Some(
                Bundle::parse(verified(&member)?)
                    .map_err(|error| format!("bootloader bundle {member:?}: {error}"))?,
            ),
            None => None,
        };
        Ok(Self {
            board,
            app_version: text("app_version"),
            images,
            bundle,
        })
    }
}

fn parse_u32(text: &str) -> Result<u32, String> {
    let t = text.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(h) => u32::from_str_radix(h, 16),
        None => t.parse(),
    }
    .map_err(|_| format!("bad slot base {text:?} in the manifest"))
}

/// Anything the station can send, recognised by its content.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    Delta(Vec<u8>),
    Image(Image),
    Bundle(Bundle),
    Package(Package),
}

impl Source {
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.starts_with(b"PK\x03\x04") {
            return Package::parse(&bytes).map(Self::Package);
        }
        if bytes.len() < 4 {
            return Err(".seds artifact is too small to contain a LaunchCore header".into());
        }
        match le32(&bytes, 0) {
            DELTA_MAGIC => {
                super::validate_live_ota_artifact(&bytes)?;
                Ok(Self::Delta(bytes))
            }
            IMAGE_MAGIC => Image::parse(bytes).map(Self::Image),
            BUNDLE_MAGIC => Bundle::parse(bytes).map(Self::Bundle),
            _ => Err(
                "unrecognised .seds file: not a LaunchCore delta, image, bundle or package".into(),
            ),
        }
    }

    pub(crate) fn bundle(&self) -> Option<&Bundle> {
        match self {
            Self::Package(p) => p.bundle.as_ref(),
            Self::Bundle(b) => Some(b),
            _ => None,
        }
    }

    /// (firmware, bootloader) this file can install.
    pub(crate) fn offers(&self) -> (bool, bool) {
        match self {
            Self::Delta(_) | Self::Image(_) => (true, false),
            Self::Bundle(b) => (b.app_size != 0, true),
            Self::Package(p) => (!p.images.is_empty(), p.bundle.is_some()),
        }
    }

    pub(crate) fn summary(&self) -> ArtifactSummary {
        let (firmware, bootloader) = self.offers();
        let bundle = self.bundle();
        let (artifact, board, app_version, slots, signed, bytes) = match self {
            Self::Delta(d) => ("launchcore_delta", None, None, vec![], None, d.len()),
            Self::Image(i) => (
                "launchcore_image",
                None,
                Some(i.version.clone()),
                vec![SlotSummary::new("?", i)],
                Some(i.signed),
                i.bytes.len(),
            ),
            Self::Bundle(b) => {
                let app = b.app().ok().flatten();
                (
                    "launchcore_bundle",
                    None,
                    app.as_ref().map(|a| a.version.clone()),
                    app.iter().map(|a| SlotSummary::new("?", a)).collect(),
                    Some(b.signed),
                    b.bytes.len(),
                )
            }
            Self::Package(p) => (
                "seds_package",
                Some(p.board.clone()),
                p.app_version.clone(),
                p.images
                    .iter()
                    .map(|(s, i)| SlotSummary::new(s, i))
                    .collect(),
                Some(p.signed()),
                0,
            ),
        };
        ArtifactSummary {
            artifact,
            board,
            app_version,
            bootloader_version: bundle.map(|b| b.bootloader_version),
            bootloader_needs_two_copies: bundle.map(Bundle::needs_first_stage),
            signed,
            slots,
            offers_firmware: firmware,
            offers_bootloader: bootloader,
            offers_full: firmware && bootloader && !matches!(self, Self::Delta(_)),
            bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct SlotSummary {
    pub(crate) slot: String,
    pub(crate) slot_base: String,
    pub(crate) version: String,
}
impl SlotSummary {
    fn new(slot: &str, image: &Image) -> Self {
        Self {
            slot: slot.to_string(),
            slot_base: format!("0x{:08X}", image.slot_base),
            version: image.version.clone(),
        }
    }
}

/// What an uploaded file holds (`POST /api/firmware/inspect`).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ArtifactSummary {
    pub(crate) artifact: &'static str,
    pub(crate) board: Option<String>,
    pub(crate) app_version: Option<String>,
    pub(crate) bootloader_version: Option<u32>,
    pub(crate) bootloader_needs_two_copies: Option<bool>,
    pub(crate) signed: Option<bool>,
    pub(crate) slots: Vec<SlotSummary>,
    pub(crate) offers_firmware: bool,
    pub(crate) offers_bootloader: bool,
    pub(crate) offers_full: bool,
    /// Size of a single artifact; 0 for a package (its parts are sent, not the archive).
    pub(crate) bytes: usize,
}
