//! RR envelope framing: CRC, markers and self-verifying kinds.

use super::*;

pub(super) fn crc(bytes: &[u8]) -> u32 {
    let mut state = u32::MAX;
    for b in bytes {
        state ^= u32::from(*b);
        for _ in 0..8 {
            state = (state >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(state & 1));
        }
    }
    !state
}
// RR v2 mesh envelope. One marker byte in 0xE0..=0xFF opens every envelope.
// This range must stay unused as the first byte of any SEDSnet frame
// (canonical, compact bundle, SDT) and of the RF scheduler's "RS" windows.
//  - CRC form, any kind 0..=16: [0xE0 + kind] payload CRC32-LE(marker + payload).
//  - Self-checked form, kinds 1..=6 only: [S(kind)] payload, no outer CRC,
//    when the payload's own last 4 bytes are the CRC32-LE of its other bytes
//    (SEDSnet canonical frames, compact bundles, SDT frames).
// S(kind) has an even-parity low nibble, so one flipped bit never turns a
// self-checked marker into another self-checked marker. Flipping bit 4 gives
// a CRC-form marker (0xE0 + the low nibble), whose outer CRC then fails: the
// last four bytes are the SDK frame's own CRC, which excludes the marker.
pub(crate) const RR_CRC_BASE: u8 = 0xE0;
pub(super) const RR_MAX_KIND: u8 = 16;
/// S(1)..S(6).
pub(super) const RR_SELF_CHECKED: [u8; 6] = [0xF3, 0xF5, 0xF6, 0xF9, 0xFA, 0xFC];
/// Envelope bytes beyond the payload: CRC form / self-checked form.
pub(crate) const RR_CRC_OVERHEAD: usize = 5;
pub(crate) const RR_SELF_CHECKED_OVERHEAD: usize = 1;
/// Kind and whether the marker is the self-checked form.
pub(super) fn rr_marker(marker: u8) -> Option<(u8, bool)> {
    if (RR_CRC_BASE..=RR_CRC_BASE + RR_MAX_KIND).contains(&marker) {
        return Some((marker - RR_CRC_BASE, false));
    }
    RR_SELF_CHECKED
        .iter()
        .position(|&s| s == marker)
        .map(|i| (i as u8 + 1, true))
}
/// The payload ends in the CRC32-LE of its preceding bytes.
pub(super) fn self_verifying(payload: &[u8]) -> bool {
    payload.len() >= 4 && {
        let n = payload.len() - 4;
        crc(&payload[..n]) == u32::from_le_bytes(payload[n..].try_into().unwrap())
    }
}
/// The first byte claims an RR envelope (valid marker or not). Such bytes
/// are never a bare SEDSnet frame.
pub(crate) fn is_envelope(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|&b| b >= RR_CRC_BASE)
}
/// The envelope's kind from its marker alone; the CRC is not checked.
pub(crate) fn kind_of(bytes: &[u8]) -> Option<u8> {
    rr_marker(*bytes.first()?).map(|(kind, _)| kind)
}
/// The envelope's payload without checking its CRC (for classification of
/// frames this station built). Self-checked payloads keep their own CRC.
pub(crate) fn payload_unchecked(bytes: &[u8]) -> Option<&[u8]> {
    match rr_marker(*bytes.first()?)? {
        (_, true) => bytes.get(1..),
        (_, false) => bytes.get(1..bytes.len().checked_sub(4)?),
    }
}
/// The envelope's bytes beyond its payload from its marker alone: 1 for the
/// self-checked form, 5 for the CRC form (link framing v2 sends only the
/// self-checked station write bare).
pub(crate) fn envelope_overhead(bytes: &[u8]) -> Option<usize> {
    rr_marker(*bytes.first()?).map(|(_, self_checked)| {
        if self_checked {
            RR_SELF_CHECKED_OVERHEAD
        } else {
            RR_CRC_OVERHEAD
        }
    })
}
/// `encode` for the link framing (comms::link_frame_v2), which restores the
/// envelope version 1 carried a station write in.
pub(crate) fn encode_envelope(kind: u8, payload: &[u8]) -> Vec<u8> {
    encode(kind, payload)
}
/// Wraps `payload`: the self-checked form when the kind allows it and the
/// payload carries its own CRC, the CRC form otherwise.
pub(crate) fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
    debug_assert!(kind <= RR_MAX_KIND);
    if (1..=6).contains(&kind) && payload.len() >= 5 && self_verifying(payload) {
        let mut v = Vec::with_capacity(payload.len() + RR_SELF_CHECKED_OVERHEAD);
        v.push(RR_SELF_CHECKED[usize::from(kind - 1)]);
        v.extend_from_slice(payload);
        return v;
    }
    let mut v = Vec::with_capacity(payload.len() + RR_CRC_OVERHEAD);
    v.push(RR_CRC_BASE + kind);
    v.extend_from_slice(payload);
    v.extend_from_slice(&crc(&v).to_le_bytes());
    v
}
#[cfg(test)]
impl Mesh {
    /// This primary's next HEALTH frame as the RRLS hears it.
    pub(crate) fn health_frame_for_test(&mut self, direct: bool) -> Vec<u8> {
        let mut payload = self.session.to_le_bytes().to_vec();
        payload.extend_from_slice(&self.sequence.to_le_bytes());
        payload.push(if direct { HEALTH_DIRECT } else { 0 } | HEALTH_AV_BAY_ROUTED);
        self.sequence = self.sequence.wrapping_add(1);
        encode(HEALTH, &payload)
    }
    /// Queued station-state frames and their priorities, oldest first.
    pub(crate) fn queued_station_state_for_test(&self) -> Vec<(Vec<u8>, u8)> {
        self.queue
            .iter()
            .filter(|q| kind_of(&q.frame.bytes) == Some(STATION_STATE))
            .map(|q| (q.frame.bytes.clone(), q.priority))
            .collect()
    }
    /// Removes and returns the oldest queued station-state frame (it was sent).
    pub(crate) fn take_station_state_for_test(&mut self) -> Option<Vec<u8>> {
        let index = self
            .queue
            .iter()
            .position(|q| kind_of(&q.frame.bytes) == Some(STATION_STATE))?;
        let queued = self.queue.remove(index)?;
        self.bytes -= queued.frame.bytes.len();
        Some(queued.frame.bytes)
    }
    /// A HOST_CONTROL frame waits (an RRLS command or observe refresh).
    pub(crate) fn queue_control_for_test(&mut self, now: u64) {
        self.enqueue(
            Outgoing {
                command: true,
                bytes: encode(HOST_CONTROL, b"control"),
            },
            254,
            now,
        );
    }
    pub(crate) fn begin_owed_for_test(&mut self, now: u64) -> Option<Vec<u8>> {
        let tx = self.begin_owed_settings_transmission(now)?;
        let bytes = tx.frame().bytes.clone();
        self.finish_bounded_transmission(tx, true);
        Some(bytes)
    }
    pub(crate) fn begin_any_for_test(&mut self, now: u64) -> Option<Vec<u8>> {
        let tx = self.begin_bounded_transmission(now, 0, false, 1)?;
        let bytes = tx.frame().bytes.clone();
        self.finish_bounded_transmission(tx, true);
        Some(bytes)
    }
    pub(crate) fn begin_critical_for_test(&mut self, now: u64) -> Option<Vec<u8>> {
        let tx = self.begin_bounded_transmission(now, 254, false, 1)?;
        let bytes = tx.frame().bytes.clone();
        self.finish_bounded_transmission(tx, true);
        Some(bytes)
    }
}
/// An RR envelope of `kind` (radio_reject_test fixtures).
#[cfg(test)]
pub(crate) fn rr_frame_for_test(kind: u8, payload: &[u8]) -> Vec<u8> {
    encode(kind, payload)
}
/// A station-state frame with an arbitrary session and revision.
#[cfg(test)]
pub(crate) fn station_state_frame_for_test(session: u32, revision: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = vec![crate::station_state::VERSION];
    payload.extend_from_slice(&session.to_le_bytes());
    payload.extend_from_slice(&revision.to_le_bytes());
    payload.extend_from_slice(body);
    encode(STATION_STATE, &payload)
}
#[cfg(test)]
pub(crate) trait RrKind {
    /// The RR envelope kind, or 0xFF when the marker is not a valid one.
    fn rr_kind(&self) -> u8;
}
#[cfg(test)]
impl RrKind for [u8] {
    fn rr_kind(&self) -> u8 {
        kind_of(self).unwrap_or(u8::MAX)
    }
}
/// The SEDSnet frame inside an RR mesh wrapper, or the bytes unchanged.
pub(crate) fn sdk_payload_of(bytes: &[u8]) -> &[u8] {
    if is_envelope(bytes) {
        decode(bytes).map_or(bytes, |(_, data)| data)
    } else {
        bytes
    }
}
/// The envelope's integrity: a valid marker, and its outer CRC (CRC form) or
/// the payload's own trailing CRC (self-checked form). No length ceiling.
pub(crate) fn envelope_valid(bytes: &[u8]) -> bool {
    match bytes.first().and_then(|&b| rr_marker(b)) {
        Some((_, true)) => bytes.len() >= 1 + 4 && self_verifying(&bytes[1..]),
        Some((_, false)) => bytes.len() >= RR_CRC_OVERHEAD && self_verifying(bytes),
        None => false,
    }
}
/// Checks an envelope (its outer CRC, or the self-checked payload's own CRC)
/// and returns its kind and payload.
pub(crate) fn decode(bytes: &[u8]) -> Option<(u8, &[u8])> {
    let (kind, self_checked) = rr_marker(*bytes.first()?)?;
    let overhead = if self_checked {
        RR_SELF_CHECKED_OVERHEAD
    } else {
        RR_CRC_OVERHEAD
    };
    if bytes.len() > MAX_PAYLOAD + overhead || !envelope_valid(bytes) {
        return None;
    }
    Some((kind, payload_unchecked(bytes)?))
}
/// A captured RR v1 envelope ("RR" 1 kind payload CRC32) re-encoded as RR v2,
/// so recorded fixtures keep their payloads; any other bytes are unchanged.
#[cfg(test)]
pub(crate) fn from_rr_v1_for_test(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() >= 8 && bytes.starts_with(b"RR\x01") {
        let n = bytes.len() - 4;
        if crc(&bytes[..n]) == u32::from_le_bytes(bytes[n..].try_into().unwrap()) {
            return encode(bytes[3], &bytes[4..n]);
        }
    }
    bytes.to_vec()
}
