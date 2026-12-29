//! Radio link framing v2 (radio link design 4.1, rows L7 and A2-A4;
//! docs/backend/radio-slot-grid.md "Link version 2").
//!
//! ```text
//! byte 0   sync0: B5 SEDSnet frame | B6 link-own frame | B7 ASCII
//! byte 1   sync1: 0 1 0 E r n n n   E = end of turn, r = 0, nnn = link node
//!          (0 RF/root, 1 GS, 2 RRLS, 3..7 mesh)
//! byte 2-3 u16 LE: bits 0-10 length (1..2047), 11-12 link class,
//!          13 relay repeat, 14-15 reserved (0)
//! byte 4   CRC-8 (poly 0x07, init 0, no reflection) over bytes 0-3
//! payload  the SEDSnet frame (B5) or link-own message (B6), each ending in
//!          its own CRC32
//! ```
//!
//! The 5 B header replaces version 1's `[sync0 sync1][len]` and the 1 B RR
//! marker, so a station frame keeps its size. Station direct writes go
//! without the RR envelope (B5 from node 1); the envelope lives only inside
//! B6 frames (mesh control, relays, the RRLS's own kinds). B6 also carries
//! RF's beacon v2.
//!
//! This stage writes link class Normal and no relay-repeat bit, and sets E on
//! no frame: the link classes, the relay-repeat bit and free yields come with
//! the SEDSnet 12.0 pull loop (its `LinkHints`). Receivers ignore them now.
//!
//! The rest of the backend still speaks version 1's view of a frame (a data
//! frame, or a command frame that may hold an RR envelope). `encode_v1_body`
//! and `decode_to_v1_body` translate at the UART boundary, both ways, so the
//! mesh and the RRLS are unchanged: a station write in the self-checked RR
//! envelope of kind AV_BAY_DATA leaves as its bare SEDSnet frame in B5, and a
//! B5 frame heard from a ground node comes back in that same envelope.

use crate::rrls;

pub(crate) const SYNC_SEDSNET: u8 = 0xB5;
pub(crate) const SYNC_LINK: u8 = 0xB6;
pub(crate) const SYNC_ASCII: u8 = 0xB7;
pub(crate) const HEADER_BYTES: usize = 5;
pub(crate) const MAX_LEN: usize = 2047;
/// Link node ids (sync1 bits 0-2).
pub(crate) const NODE_RF: u8 = 0;
pub(crate) const NODE_GS: u8 = 1;
pub(crate) const NODE_RRLS: u8 = 2;
/// sync1 = 0 1 0 E r n n n: the fixed bits and their mask.
const SYNC1_FIXED: u8 = 0b0100_0000;
const SYNC1_FIXED_MASK: u8 = 0b1110_1000;
const SYNC1_END_OF_TURN: u8 = 0b0001_0000;
const LEN_MASK: u16 = 0x07FF;
const CLASS_SHIFT: u16 = 11;
const RELAY_REPEAT: u16 = 1 << 13;
const RESERVED: u16 = 0b11 << 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sync {
    SedsNet,
    Link,
    Ascii,
}
/// The header's 2-bit link class. Only Normal is written in this stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkClass {
    Normal = 0,
    Bulk = 1,
    Control = 2,
    Safety = 3,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub sync: Sync,
    pub end_of_turn: bool,
    pub node: u8,
    pub len: usize,
    pub class: LinkClass,
    pub relay_repeat: bool,
}
/// CRC-8, polynomial 0x07, initial value 0, no reflection, no final XOR
/// (CRC-8/SMBUS; check value 0xF4 for "123456789").
pub(crate) fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}
pub(crate) fn is_sync0(byte: u8) -> bool {
    matches!(byte, SYNC_SEDSNET | SYNC_LINK | SYNC_ASCII)
}
pub(crate) fn is_sync1(byte: u8) -> bool {
    byte & SYNC1_FIXED_MASK == SYNC1_FIXED
}
impl Header {
    pub(crate) fn encode(&self) -> [u8; HEADER_BYTES] {
        let sync0 = match self.sync {
            Sync::SedsNet => SYNC_SEDSNET,
            Sync::Link => SYNC_LINK,
            Sync::Ascii => SYNC_ASCII,
        };
        let sync1 = SYNC1_FIXED
            | if self.end_of_turn {
                SYNC1_END_OF_TURN
            } else {
                0
            }
            | (self.node & 0b111);
        let word = (self.len as u16 & LEN_MASK)
            | ((self.class as u16) << CLASS_SHIFT)
            | if self.relay_repeat { RELAY_REPEAT } else { 0 };
        let [lo, hi] = word.to_le_bytes();
        let head = [sync0, sync1, lo, hi];
        [sync0, sync1, lo, hi, crc8(&head)]
    }
    /// A valid header at the start of `bytes`: a known sync0, sync1's fixed
    /// bits, no reserved bit, a length of 1..=2047 and its CRC-8.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Header> {
        let head = bytes.get(..HEADER_BYTES)?;
        let sync = match head[0] {
            SYNC_SEDSNET => Sync::SedsNet,
            SYNC_LINK => Sync::Link,
            SYNC_ASCII => Sync::Ascii,
            _ => return None,
        };
        if !is_sync1(head[1]) || crc8(&head[..4]) != head[4] {
            return None;
        }
        let word = u16::from_le_bytes([head[2], head[3]]);
        let len = usize::from(word & LEN_MASK);
        if word & RESERVED != 0 || len == 0 {
            return None;
        }
        Some(Header {
            sync,
            end_of_turn: head[1] & SYNC1_END_OF_TURN != 0,
            node: head[1] & 0b111,
            len,
            class: match (word >> CLASS_SHIFT) & 0b11 {
                0 => LinkClass::Normal,
                1 => LinkClass::Bulk,
                2 => LinkClass::Control,
                _ => LinkClass::Safety,
            },
            relay_repeat: word & RELAY_REPEAT != 0,
        })
    }
}
/// One v2 frame: `payload` behind a Normal-class header from `node`.
pub(crate) fn build(sync: Sync, node: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.is_empty() || payload.len() > MAX_LEN {
        return Err(format!(
            "packet too large to send over the v2 radio link: {} bytes",
            payload.len()
        ));
    }
    let header = Header {
        sync,
        end_of_turn: false,
        node,
        len: payload.len(),
        class: LinkClass::Normal,
        relay_repeat: false,
    };
    let mut framed = Vec::with_capacity(HEADER_BYTES + payload.len());
    framed.extend_from_slice(&header.encode());
    framed.extend_from_slice(payload);
    Ok(framed)
}
/// The payload ends in the CRC32-LE of its other bytes.
fn ends_in_crc32(bytes: &[u8]) -> bool {
    bytes.len() >= 5 && {
        let n = bytes.len() - 4;
        crc32fast::hash(&bytes[..n]) == u32::from_le_bytes(bytes[n..].try_into().unwrap())
    }
}
/// The payload's own integrity: a SEDSnet frame (B5) ends in its CRC32; a
/// link-own message (B6) is a valid RR envelope or ends in its CRC32 (the
/// beacon). ASCII carries none.
pub(crate) fn payload_valid(sync: Sync, payload: &[u8]) -> bool {
    match sync {
        Sync::SedsNet => ends_in_crc32(payload),
        Sync::Link => {
            if rrls::is_envelope(payload) {
                rrls::envelope_valid(payload)
            } else {
                ends_in_crc32(payload)
            }
        }
        Sync::Ascii => true,
    }
}
/// This process's link node: 2 on an RRLS, 1 on the station.
pub(crate) fn own_node() -> u8 {
    if rrls::is_rrls() { NODE_RRLS } else { NODE_GS }
}
/// The RR envelope kind of a station's own SEDSnet write (rrls AV_BAY_DATA).
const AV_BAY_DATA: u8 = 5;
/// A version 1 frame body as version 2 writes it from `node`: a station
/// SEDSnet write in the self-checked RR envelope of kind AV_BAY_DATA goes
/// bare in B5; any other command body (an RR envelope, a link message) in B6;
/// a plain data body in B5.
pub(crate) fn encode_v1_body(node: u8, command: bool, body: &[u8]) -> Result<Vec<u8>, String> {
    if command {
        if let Some(inner) = station_sdk_write(body) {
            return build(Sync::SedsNet, node, inner);
        }
        return build(Sync::Link, node, body);
    }
    build(Sync::SedsNet, node, body)
}
/// The bare SEDSnet frame of a station write: the self-checked envelope of
/// kind AV_BAY_DATA (its payload carries its own CRC32).
fn station_sdk_write(body: &[u8]) -> Option<&[u8]> {
    if rrls::kind_of(body) != Some(AV_BAY_DATA) || rrls::envelope_overhead(body)? != 1 {
        return None;
    }
    let inner = rrls::payload_unchecked(body)?;
    ends_in_crc32(inner).then_some(inner)
}
/// What a received v2 frame is in version 1's terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum V1Body {
    Data(Vec<u8>),
    Command(Vec<u8>),
    Ascii(Vec<u8>),
    /// Not for the ground (a beacon from a node other than RF).
    Drop,
}
/// The version 1 view of a received v2 frame whose payload is valid: B5
/// from RF is a plain data frame; B5 from a ground node is that node's own
/// write, back in the self-checked envelope of kind AV_BAY_DATA (as version 1
/// carried it); B6 is a command frame as is; B7 ASCII. A beacon is RF's only.
pub(crate) fn decode_to_v1_body(header: &Header, payload: &[u8]) -> V1Body {
    match header.sync {
        Sync::SedsNet if header.node == NODE_RF => V1Body::Data(payload.to_vec()),
        Sync::SedsNet => V1Body::Command(rrls::encode_envelope(AV_BAY_DATA, payload)),
        Sync::Link
            if header.node != NODE_RF
                && payload.starts_with(&super::slot_grid::BEACON_MAGIC)
                && !rrls::is_envelope(payload) =>
        {
            V1Body::Drop
        }
        Sync::Link => V1Body::Command(payload.to_vec()),
        Sync::Ascii => V1Body::Ascii(payload.to_vec()),
    }
}

#[cfg(test)]
#[path = "link_frame_v2_tests.rs"]
mod tests;
