//! Synthetic LaunchCore artifacts for tests: made-up payloads, no keys. A
//! "signed" flag or signature size only sets the header field; the bytes are
//! zeros, which no board would accept.
use super::package::{BUNDLE_HEADER_SIZE, BUNDLE_MAGIC, IMAGE_MAGIC};
use super::plan::SlotStatus;

pub(crate) const SLOT_A: u32 = 0x9004_0000;
pub(crate) const SLOT_B: u32 = 0x9104_0000;
const IMAGE_HEADER: usize = 256;

fn sha(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .to_vec()
}
fn put(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn image(slot_base: u32, version: [u32; 3], payload_len: usize) -> Vec<u8> {
    let payload = (0..payload_len)
        .map(|i| (i as u32 ^ slot_base >> 16 ^ version[2]) as u8)
        .collect::<Vec<_>>();
    let mut b = vec![0_u8; IMAGE_HEADER];
    put(&mut b, 0, IMAGE_MAGIC);
    b[4..6].copy_from_slice(&1_u16.to_le_bytes());
    b[6..8].copy_from_slice(&(IMAGE_HEADER as u16).to_le_bytes());
    put(&mut b, 8, payload.len() as u32);
    put(&mut b, 12, crc32fast::hash(&payload));
    b[16..48].copy_from_slice(&sha(&payload));
    put(&mut b, 48, version[0]);
    put(&mut b, 52, version[1]);
    put(&mut b, 56, version[2]);
    put(&mut b, 64, 1 << 4); // application, unsigned
    put(&mut b, 68, slot_base);
    put(&mut b, 72, slot_base + IMAGE_HEADER as u32);
    put(&mut b, 80, slot_base + IMAGE_HEADER as u32 + 0x101);
    let crc = crc32fast::hash(&b[..160]);
    put(&mut b, 160, crc);
    b.extend_from_slice(&payload);
    b
}

/// A bootloader-only bundle. `ram_linked`: the bootloader's reset vector
/// points into RAM (a two-copy board's bootloader).
pub(crate) fn bundle(version: u32, ram_linked: bool, bootloader_len: usize) -> Vec<u8> {
    let mut bootloader = vec![0xA5_u8; bootloader_len.max(8)];
    let reset = if ram_linked { 0x2400_0101 } else { 0x0800_0101 };
    put(&mut bootloader, 4, reset);
    let offset = BUNDLE_HEADER_SIZE.next_multiple_of(256);
    let mut b = vec![0_u8; offset];
    put(&mut b, 0, BUNDLE_MAGIC);
    b[4..6].copy_from_slice(&1_u16.to_le_bytes());
    b[6..8].copy_from_slice(&(BUNDLE_HEADER_SIZE as u16).to_le_bytes());
    put(&mut b, 8, (offset + bootloader.len()) as u32);
    put(&mut b, 12, offset as u32);
    put(&mut b, 16, bootloader.len() as u32);
    put(&mut b, 20, version);
    put(&mut b, 24, crc32fast::hash(&bootloader));
    b[28..60].copy_from_slice(&sha(&bootloader));
    let crc = crc32fast::hash(&b[..168]);
    put(&mut b, 168, crc);
    b.extend_from_slice(&bootloader);
    b
}

/// A `.seds` package (LaunchCore docs/seds_package.md, format 1).
pub(crate) fn package(board: &str, images: &[(&str, Vec<u8>)], bundle: Option<Vec<u8>>) -> Vec<u8> {
    let mut members = Vec::new();
    let mut image_names = serde_json::Map::new();
    let mut bases = serde_json::Map::new();
    for (slot, data) in images {
        let name = format!("slot{slot}.launchcore.img");
        image_names.insert(slot.to_string(), name.clone().into());
        let base = u32::from_le_bytes(data[68..72].try_into().unwrap());
        bases.insert(slot.to_string(), format!("0x{base:08X}").into());
        members.push((name, data.clone()));
    }
    let mut manifest = serde_json::json!({
        "format": 1, "board": board, "app_version": "1.2.3",
        "images": image_names, "slot_base": bases, "signed": false,
    });
    if let Some(bundle) = bundle {
        manifest["bootloader_bundle"] = "bootloader.lcbundle".into();
        manifest["bootloader_version"] =
            u32::from_le_bytes(bundle[20..24].try_into().unwrap()).into();
        members.push(("bootloader.lcbundle".into(), bundle));
    }
    let hashes = members
        .iter()
        .map(|(n, d)| {
            let hex = sha(d)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            (n.clone(), serde_json::Value::from(hex))
        })
        .collect::<serde_json::Map<_, _>>();
    manifest["sha256"] = hashes.into();
    package_with_manifest(&manifest, &members)
}

pub(crate) fn package_with_manifest(
    manifest: &serde_json::Value,
    members: &[(String, Vec<u8>)],
) -> Vec<u8> {
    let mut zip = crate::flight_review::zip::Zip::new(0);
    zip.add("manifest.json", manifest.to_string().as_bytes());
    for (name, data) in members {
        zip.add(name, data);
    }
    zip.finish()
}

/// A slot receiver's STATUS answer.
pub(crate) fn slots(copies: u8, bootloader_version: u32, target: Option<u32>) -> SlotStatus {
    SlotStatus {
        max_chunk: 448,
        active_slot: u8::from(target == Some(SLOT_A)),
        target_slot: target.map(|base| u8::from(base == SLOT_B)),
        target_slot_base: target,
        active_app_version: 0x0102_0200,
        bootloader_version,
        bootloader_copies: copies,
        bootloader_on_trial: false,
    }
}

/// A LaunchCore delta with a valid header and made-up records.
pub(crate) fn delta(records_len: usize) -> Vec<u8> {
    const HEADER: usize = 100;
    let mut d = vec![0_u8; HEADER];
    put(&mut d, 0, super::package::DELTA_MAGIC);
    d[4..6].copy_from_slice(&1_u16.to_le_bytes());
    d[6..8].copy_from_slice(&(HEADER as u16).to_le_bytes());
    put(&mut d, 8, (HEADER + records_len) as u32);
    put(&mut d, 12, 2048);
    put(&mut d, 24, 1);
    put(&mut d, 28, HEADER as u32);
    let crc = crc32fast::hash(&d[..96]);
    put(&mut d, 96, crc);
    d.extend((0..records_len).map(|i| (i * 7) as u8));
    d
}
