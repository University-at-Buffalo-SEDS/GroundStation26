//! RAW UART framing: building, parsing, recovering and logging link frames.

use super::*;

pub(super) fn build_raw_uart_frame(
    payload: &[u8],
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    build_link_frame(RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1, payload)
}
pub(super) fn build_raw_uart_command_frame(
    payload: &[u8],
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    build_link_frame(RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1, payload)
}
pub(super) fn build_link_frame(
    sync_0: u8,
    sync_1: u8,
    payload: &[u8],
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let len = payload.len();
    if len == 0 || len > STREAM_PACKET_MAX_SIZE {
        return Err(format!("packet too large to send over framed link: {len} bytes").into());
    }

    let mut framed = Vec::with_capacity(RAW_UART_FRAME_HEADER_SIZE + len);
    framed.push(sync_0);
    framed.push(sync_1);
    framed.extend_from_slice(&(len as u16).to_le_bytes());
    framed.extend_from_slice(payload);
    Ok(framed)
}
/// The framing a link speaks: version 1 (`A5 5A`/`A6 5B`/`A7 7A` + u16
/// length) everywhere but on the radio link with link version 2 selected
/// (link_frame_v2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LinkFraming {
    #[default]
    V1,
    V2,
}
impl LinkFraming {
    /// The radio link's framing: the link version in use.
    pub(crate) fn for_radio() -> Self {
        match slot_grid::link_version() {
            slot_grid::LinkVersion::V1 => Self::V1,
            slot_grid::LinkVersion::V2 => Self::V2,
        }
    }
    /// Header bytes per frame. In version 2 a station write loses its 1 B RR
    /// marker, so `body + header_bytes()` over-counts it by one byte (never
    /// under): the admission bound stays safe.
    pub(crate) const fn header_bytes(self) -> usize {
        match self {
            Self::V1 => RAW_UART_FRAME_HEADER_SIZE,
            Self::V2 => link_frame_v2::HEADER_BYTES,
        }
    }
    /// A version 1 frame body (`command`: a command frame, which may hold an
    /// RR envelope) as this framing writes it.
    pub(crate) fn build(
        self,
        command: bool,
        body: &[u8],
    ) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
        match self {
            Self::V1 if command => build_raw_uart_command_frame(body),
            Self::V1 => build_raw_uart_frame(body),
            Self::V2 => Ok(link_frame_v2::encode_v1_body(
                link_frame_v2::own_node(),
                command,
                body,
            )?),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RawUartFrameKind {
    Data,
    Command,
    Ascii,
}
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_link_frame(payload: &[u8]) -> Option<((u8, u8), &[u8])> {
    if payload.len() < RAW_UART_FRAME_HEADER_SIZE {
        return None;
    }
    let header = match (payload[0], payload[1]) {
        (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        | (RAW_UART_FRAME_SYNC_1, RAW_UART_FRAME_SYNC_0) => {
            (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        }
        (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        | (RAW_UART_COMMAND_SYNC_1, RAW_UART_COMMAND_SYNC_0) => {
            (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        }
        (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1) => {
            (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1)
        }
        _ => return None,
    };
    let len = u16::from_le_bytes([payload[2], payload[3]]) as usize;
    if payload.len() < RAW_UART_FRAME_HEADER_SIZE + len {
        return None;
    }
    Some((
        header,
        &payload[RAW_UART_FRAME_HEADER_SIZE..RAW_UART_FRAME_HEADER_SIZE + len],
    ))
}
pub(super) fn parse_radio_window_update(payload: &[u8]) -> Option<RadioWindowUpdate> {
    if payload.len() < 7
        || payload[0] != RADIO_SCHED_MAGIC_0
        || payload[1] != RADIO_SCHED_MAGIC_1
        || payload[2] != RADIO_SCHED_VERSION
    {
        return None;
    }
    let kind = match payload[3] {
        0 => RadioWindowKind::DownlinkOpen,
        1 => RadioWindowKind::UplinkOpen,
        _ => return None,
    };
    Some(RadioWindowUpdate {
        kind,
        seq: payload[4],
        credit: payload[5].max(1) as usize,
        turnaround_ms: if payload.len() >= 9 {
            u16::from_le_bytes([payload[7], payload[8]]) as u64
        } else {
            0
        },
        received_at: std::time::Instant::now(),
    })
}
pub(super) fn drain_raw_uart_buffered_frames(
    rx_buf: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    raw_uart_data_frames: &mut VecDeque<Vec<u8>>,
    raw_uart_data_trailing: &mut VecDeque<usize>,
    radio_window_updates: &mut VecDeque<RadioWindowUpdate>,
    protocol: &SerialProtocol,
) -> TelemetryResult<bool> {
    let mut processed_any = false;
    loop {
        let Some((frame_kind, payload)) = take_raw_uart_framed_payload_with_clock(
            rx_buf,
            wait,
            Instant::now(),
            crate::simulation_clock_ms(),
        )?
        else {
            return Ok(processed_any);
        };
        processed_any = true;
        match frame_kind {
            RawUartFrameKind::Data => {
                note_heard_frame_of(&payload, false);
                raw_uart_data_frames.push_back(payload);
                raw_uart_data_trailing.push_back(rx_buf.len());
            }
            RawUartFrameKind::Command => {
                note_heard_frame_of(&payload, true);
                if let Some(update) = parse_radio_window_update(&payload) {
                    maybe_log_raw_uart_command_frame(
                        "accepted radio window command frame",
                        &payload,
                        Some(update),
                        protocol,
                    );
                    radio_window_updates.push_back(update);
                } else {
                    maybe_log_raw_uart_command_frame(
                        "rejected raw UART command frame",
                        &payload,
                        None,
                        protocol,
                    );
                }
            }
            RawUartFrameKind::Ascii => {}
        }
    }
}
pub(super) fn take_raw_uart_framed_payload_with_clock(
    rx_buf: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    wall: Instant,
    simulated_ms: Option<u64>,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    if wait.framing == LinkFraming::V2 {
        return take_v2_framed_payload_with_clock(rx_buf, wait, wall, simulated_ms);
    }
    if wait.failed_prefix != 0 {
        bound_raw_uart_buffer(rx_buf, &mut wait.failed_prefix);
        if let Some(offset) = raw_uart_recovery_anchor(rx_buf, wait.failed_prefix) {
            discard_raw_uart_prefix(rx_buf, offset, &mut wait.failed_prefix);
            wait.failed_prefix = 0;
            wait.started = None;
        } else if wait.failed_prefix != 0 {
            // Never resynchronize on an apparent sync inside the rejected
            // span: its bytes are payload of a frame that failed its CRC, and
            // a false header there would surface garbage or swallow the next
            // real frame. Wait for a header after the span.
            return Ok(None);
        }
    }
    loop {
        let result = match take_raw_uart_framed_payload_recovering(rx_buf, &mut wait.failed_prefix)
        {
            Ok(result) => result,
            Err(error) => {
                wait.started = None;
                return Err(error);
            }
        };
        if result.is_some() || rx_buf.len() < RAW_UART_FRAME_HEADER_SIZE {
            wait.started = None;
            return Ok(result);
        }
        let frame_len = u16::from_le_bytes([rx_buf[2], rx_buf[3]]) as usize;
        // The parser may have discarded an empty/invalid header. Continue
        // resynchronizing now instead of waiting for another serial read.
        if raw_uart_sync_kind(rx_buf[0], rx_buf[1]).is_none()
            || frame_len == 0
            || frame_len > STREAM_PACKET_MAX_SIZE
            || rx_buf.len() >= RAW_UART_FRAME_HEADER_SIZE + frame_len
        {
            wait.started = None;
            continue;
        }
        let header = rx_buf[..RAW_UART_FRAME_HEADER_SIZE].try_into().unwrap();
        let restart = wait.started.as_ref().is_none_or(|started| {
            started.header != header
                || matches!((simulated_ms, started.simulated_ms),
                (Some(now), Some(before)) if now < before)
        });
        if restart {
            wait.started = Some(RawUartPartialStart {
                header,
                wall,
                simulated_ms,
            });
            return Ok(None);
        }
        let started = wait.started.as_ref().unwrap();
        let elapsed = match (simulated_ms, started.simulated_ms) {
            (Some(now), Some(before)) => Duration::from_millis(now.saturating_sub(before)),
            _ => wall.saturating_duration_since(started.wall),
        };
        if elapsed < wait.timeout {
            return Ok(None);
        }
        maybe_log_raw_uart_parse_issue("expired incomplete raw UART frame", rx_buf);
        // Preserve an intact following frame, including its sync. Never scan
        // inside a valid, unexpired payload for an apparent nested frame.
        discard_raw_uart_prefix(rx_buf, 1, &mut wait.failed_prefix);
        wait.started = None;
    }
}
#[cfg(test)]
pub(super) fn take_raw_uart_framed_payload(
    rx_buf: &mut Vec<u8>,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    take_raw_uart_framed_payload_recovering(rx_buf, &mut 0)
}
pub(super) fn discard_raw_uart_prefix(
    rx_buf: &mut Vec<u8>,
    count: usize,
    failed_prefix: &mut usize,
) {
    rx_buf.drain(..count);
    *failed_prefix = failed_prefix.saturating_sub(count);
}
pub(super) fn bound_raw_uart_buffer(rx_buf: &mut Vec<u8>, failed_prefix: &mut usize) {
    if rx_buf.len() > RAW_UART_MAX_FRAME_BYTES {
        let drop_len = rx_buf.len() - RAW_UART_MAX_FRAME_BYTES;
        maybe_log_raw_uart_parse_issue(
            "dropping oversized raw UART buffer",
            &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
        );
        discard_raw_uart_prefix(rx_buf, drop_len, failed_prefix);
    }
}
/// Link framing v2 receive (link_frame_v2): the next complete frame with a
/// valid header CRC-8 and a valid payload CRC32, in version 1's terms. Bytes
/// before a valid header are dropped. A frame whose payload fails its CRC32
/// loses one byte, and its remaining bytes (`wait.failed_prefix`) are never
/// taken for a header unless the whole frame found there is valid (as in
/// version 1): its bytes are payload of a damaged frame. An incomplete frame
/// waits `wait.timeout`, then loses one byte.
///
/// Known limit (kept on purpose): a real frame that starts inside the failed
/// span and is not yet complete in the buffer cannot be told from a false
/// header there, so a header-shaped run in its tail past the span is taken
/// first and the real frame's start is dropped (one lost frame, which the
/// reliable retries recover). Waiting for every undecided candidate inside
/// the span instead would let a false header claiming up to 2047 B hold a
/// real ABORT behind it for that many bytes.
pub(super) fn take_v2_framed_payload_with_clock(
    rx_buf: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    wall: Instant,
    simulated_ms: Option<u64>,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    use link_frame_v2::{HEADER_BYTES, Header, V1Body, is_sync0, is_sync1};
    loop {
        bound_raw_uart_buffer(rx_buf, &mut wait.failed_prefix);
        // The first valid header; a candidate cut short by the buffer's end
        // is kept for the next read. Inside the failed span only a complete
        // valid frame counts.
        let mut start = None;
        let mut header = None;
        for offset in 0..rx_buf.len() {
            if !is_sync0(rx_buf[offset]) {
                continue;
            }
            let inside = offset < wait.failed_prefix;
            match rx_buf.get(offset + 1) {
                None if inside => continue,
                None => {
                    start = Some(offset);
                    break;
                }
                Some(&sync1) if !is_sync1(sync1) => continue,
                Some(_) => {}
            }
            if rx_buf.len() < offset + HEADER_BYTES {
                if inside {
                    continue;
                }
                start = Some(offset);
                break;
            }
            let Some(found) = Header::decode(&rx_buf[offset..]) else {
                continue;
            };
            if inside
                && !rx_buf
                    .get(offset + HEADER_BYTES..offset + HEADER_BYTES + found.len)
                    .is_some_and(|payload| link_frame_v2::payload_valid(found.sync, payload))
            {
                continue;
            }
            start = Some(offset);
            header = Some(found);
            break;
        }
        let drop_len = match start {
            Some(offset) => offset,
            // Nothing yet: keep the failed span's bytes (a valid frame may
            // still complete inside it), drop the rest.
            None if wait.failed_prefix > 0 => return Ok(None),
            None => rx_buf.len(),
        };
        if drop_len > 0 {
            maybe_log_raw_uart_parse_issue(
                "dropping bytes before a v2 radio frame header",
                &rx_buf[..drop_len.min(RAW_UART_DEBUG_PREVIEW_BYTES)],
            );
            discard_raw_uart_prefix(rx_buf, drop_len, &mut wait.failed_prefix);
            wait.started = None;
        }
        wait.failed_prefix = 0;
        let Some(header) = header else {
            return Ok(None);
        };
        let total = HEADER_BYTES + header.len;
        if rx_buf.len() < total {
            let head: [u8; RAW_UART_FRAME_HEADER_SIZE] = rx_buf[..4].try_into().unwrap();
            let restart = wait.started.as_ref().is_none_or(|started| {
                started.header != head
                    || matches!((simulated_ms, started.simulated_ms),
                        (Some(now), Some(before)) if now < before)
            });
            if restart {
                wait.started = Some(RawUartPartialStart {
                    header: head,
                    wall,
                    simulated_ms,
                });
                return Ok(None);
            }
            let started = wait.started.as_ref().unwrap();
            let elapsed = match (simulated_ms, started.simulated_ms) {
                (Some(now), Some(before)) => Duration::from_millis(now.saturating_sub(before)),
                _ => wall.saturating_duration_since(started.wall),
            };
            if elapsed < wait.timeout {
                return Ok(None);
            }
            maybe_log_raw_uart_parse_issue("expired incomplete v2 radio frame", rx_buf);
            discard_raw_uart_prefix(rx_buf, 1, &mut wait.failed_prefix);
            wait.started = None;
            continue;
        }
        wait.started = None;
        let payload = &rx_buf[HEADER_BYTES..total];
        if !link_frame_v2::payload_valid(header.sync, payload) {
            discard_raw_uart_prefix(rx_buf, 1, &mut wait.failed_prefix);
            wait.failed_prefix = total - 1;
            link_quality::crc_failure();
            return Err(TelemetryError::Unpack("raw UART v2 payload crc32 mismatch"));
        }
        let body = link_frame_v2::decode_to_v1_body(&header, payload);
        discard_raw_uart_prefix(rx_buf, total, &mut wait.failed_prefix);
        link_quality::good_frame();
        return Ok(Some(match body {
            V1Body::Data(bytes) => (RawUartFrameKind::Data, bytes),
            V1Body::Command(bytes) => (RawUartFrameKind::Command, bytes),
            V1Body::Ascii(bytes) => (RawUartFrameKind::Ascii, bytes),
            V1Body::Drop => continue,
        }));
    }
}
/// A command pair is never held for a turn when it carries an ABORT.
#[cfg(any(target_os = "linux", test))]
pub(super) fn command_pair_bypasses_turn(frames: &[(u8, &[u8])]) -> bool {
    frames.iter().any(|(_, payload)| is_abort_frame(payload))
}
/// An SDK ABORT frame (manual or automatic), whatever its framing.
pub(super) fn is_abort_frame(payload: &[u8]) -> bool {
    is_sdk_abort_frame(payload)
}
/// The SDK type of a frame a router put on a side: canonical, side-transport
/// full or compact, or a chunk. One peeker learns the header templates and
/// chunk transfers from the frames it is shown (sedsnet::side_peek).
pub(crate) fn sdk_frame_type(payload: &[u8]) -> Option<sedsnet::config::DataType> {
    static PEEKER: std::sync::Mutex<Option<sedsnet::side_peek::SideFramePeeker>> =
        std::sync::Mutex::new(None);
    PEEKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(|| sedsnet::side_peek::SideFramePeeker::new(true))
        .peek(payload)
        .map(|info| info.ty)
}
/// An SDK ABORT, whatever its framing: an ABORT wrapped as a side-transport
/// frame must never lose its priority if the framing changes.
pub(crate) fn is_sdk_abort_frame(payload: &[u8]) -> bool {
    sdk_frame_type(payload) == Some(crate::telemetry_schema::data_type("ABORT"))
}
pub(super) fn raw_uart_requires_inner_crc(kind: RawUartFrameKind, body: &[u8]) -> bool {
    // Native SDK packets have no SDT magic. Recognize their envelope without
    // trusting it, then require integrity before consuming the UART length.
    // Unrecognized opaque payloads retain the legacy framing contract.
    (kind == RawUartFrameKind::Data
        && (sedsnet::side_peek::is_side_transport_frame(body)
            || serialize::peek_frame_info_unchecked(body).is_ok()))
        || (matches!(kind, RawUartFrameKind::Data | RawUartFrameKind::Command)
            && crate::rrls::is_envelope(body))
}
pub(super) fn raw_uart_inner_crc_valid(body: &[u8]) -> bool {
    if crate::rrls::is_envelope(body) {
        return crate::rrls::envelope_valid(body);
    }
    body.len() >= 8
        && crc32fast::hash(&body[..body.len() - 4])
            == u32::from_le_bytes(body[body.len() - 4..].try_into().unwrap())
}
// Only known-rejected bytes permit lookahead. A complete CRC-valid SDK/RR frame
// can restore framing inside that span. The first candidate outside the span
// is handled normally, even when incomplete: never inspect its payload for a
// nested frame. Unexpired ordinary frames never enter this recovery path.
pub(super) fn raw_uart_recovery_anchor(rx_buf: &[u8], failed_prefix: usize) -> Option<usize> {
    let mut crc_budget = RAW_UART_RECOVERY_CRC_BUDGET_BYTES;
    let scan_len = rx_buf.len().min(RAW_UART_MAX_FRAME_BYTES);
    for offset in 0..scan_len.saturating_sub(RAW_UART_FRAME_HEADER_SIZE - 1) {
        let Some(kind) = raw_uart_sync_kind(rx_buf[offset], rx_buf[offset + 1]) else {
            continue;
        };
        let len = u16::from_le_bytes([rx_buf[offset + 2], rx_buf[offset + 3]]) as usize;
        if len == 0 || len > STREAM_PACKET_MAX_SIZE {
            continue;
        }
        if offset >= failed_prefix {
            return Some(offset);
        }
        let end = offset + RAW_UART_FRAME_HEADER_SIZE + len;
        if !matches!(kind, RawUartFrameKind::Data | RawUartFrameKind::Command)
            || len < 8
            || end > rx_buf.len()
            || len > crc_budget
        {
            continue;
        }
        crc_budget -= len;
        let body = &rx_buf[offset + RAW_UART_FRAME_HEADER_SIZE..end];
        if raw_uart_requires_inner_crc(kind, body) && raw_uart_inner_crc_valid(body) {
            return Some(offset);
        }
    }
    None
}
pub(super) fn take_raw_uart_framed_payload_recovering(
    rx_buf: &mut Vec<u8>,
    failed_prefix: &mut usize,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    bound_raw_uart_buffer(rx_buf, failed_prefix);

    let sync_pos = rx_buf
        .windows(2)
        .position(|pair| raw_uart_sync_kind(pair[0], pair[1]).is_some());
    match sync_pos {
        Some(0) => {}
        Some(pos) => {
            maybe_log_raw_uart_parse_issue(
                "dropping bytes before raw UART frame sync",
                &rx_buf[..pos.min(RAW_UART_DEBUG_PREVIEW_BYTES)],
            );
            discard_raw_uart_prefix(rx_buf, pos, failed_prefix);
        }
        None => {
            if !rx_buf.is_empty() {
                maybe_log_raw_uart_parse_issue(
                    "raw UART waiting for frame sync",
                    &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
                );
                let keep = usize::from(rx_buf.last().copied().is_some_and(is_raw_uart_sync_byte));
                let drop_len = rx_buf.len().saturating_sub(keep);
                if drop_len > 0 {
                    discard_raw_uart_prefix(rx_buf, drop_len, failed_prefix);
                }
            }
            return Ok(None);
        }
    }

    if rx_buf.len() < RAW_UART_FRAME_HEADER_SIZE {
        return Ok(None);
    }

    let frame_len = u16::from_le_bytes([rx_buf[2], rx_buf[3]]) as usize;
    if frame_len == 0 {
        maybe_log_raw_uart_parse_issue(
            "ignoring empty raw UART frame",
            &rx_buf[..RAW_UART_FRAME_HEADER_SIZE],
        );
        discard_raw_uart_prefix(rx_buf, RAW_UART_FRAME_HEADER_SIZE, failed_prefix);
        return Ok(None);
    }

    if frame_len > STREAM_PACKET_MAX_SIZE {
        maybe_log_raw_uart_parse_issue(
            &format!("invalid raw UART frame length: {frame_len}"),
            &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
        );
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        return Ok(None);
    }

    let total_len = RAW_UART_FRAME_HEADER_SIZE + frame_len;
    if rx_buf.len() < total_len {
        return Ok(None);
    }

    let Some(frame_kind) = raw_uart_sync_kind(rx_buf[0], rx_buf[1]) else {
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        return Ok(None);
    };
    let body = &rx_buf[RAW_UART_FRAME_HEADER_SIZE..total_len];
    if raw_uart_requires_inner_crc(frame_kind, body) && !raw_uart_inner_crc_valid(body) {
        // A damaged length may include the next frame's sync. Reject the
        // checksum before consuming that frame, preserving bytes for resync.
        let error = if sedsnet::side_peek::is_side_transport_frame(body) {
            "raw UART SDT crc32 mismatch"
        } else if crate::rrls::is_envelope(body) {
            "raw UART RR crc32 mismatch"
        } else {
            "raw UART native crc32 mismatch"
        };
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        *failed_prefix = total_len - 1;
        link_quality::crc_failure();
        return Err(TelemetryError::Unpack(error));
    }
    let payload = body.to_vec();
    discard_raw_uart_prefix(rx_buf, total_len, failed_prefix);
    *failed_prefix = 0;
    link_quality::good_frame();
    Ok(Some((frame_kind, payload)))
}
pub(super) fn raw_uart_sync_kind(first: u8, second: u8) -> Option<RawUartFrameKind> {
    match (first, second) {
        (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        | (RAW_UART_FRAME_SYNC_1, RAW_UART_FRAME_SYNC_0) => Some(RawUartFrameKind::Data),
        (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        | (RAW_UART_COMMAND_SYNC_1, RAW_UART_COMMAND_SYNC_0) => Some(RawUartFrameKind::Command),
        (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1) => Some(RawUartFrameKind::Ascii),
        _ => None,
    }
}
pub(super) fn is_raw_uart_sync_byte(byte: u8) -> bool {
    matches!(
        byte,
        RAW_UART_FRAME_SYNC_0
            | RAW_UART_FRAME_SYNC_1
            | RAW_UART_COMMAND_SYNC_0
            | RAW_UART_COMMAND_SYNC_1
            | RAW_UART_ASCII_SYNC_0
    )
}
pub(super) fn maybe_log_raw_uart_rx(bytes: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart rx {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_tx(bytes: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart tx {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_read_outcome(
    context: &str,
    buffered_len: usize,
    read_len: Option<usize>,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 200 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    match read_len {
        Some(n) => eprintln!("{context}: n={n} buffered={buffered_len}"),
        None => eprintln!("{context}: buffered={buffered_len}"),
    }
}
pub(super) fn maybe_log_raw_uart_read_error(
    err: &std::io::Error,
    buffered_len: usize,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!("raw_uart read error: {err}; buffered={buffered_len}");
}
pub(super) fn maybe_log_raw_uart_parse_issue(context: &str, bytes: &[u8]) {
    if !raw_uart_debug_enabled() {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 500 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "{context}; buffered {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_buffer_state(
    rx_buf: &[u8],
    context: &str,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 1_000 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "raw_uart {context}: buffered={} preview={}",
        rx_buf.len(),
        hex_preview(rx_buf, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_decoded(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart decoded {} bytes: {}",
        payload.len(),
        hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_command_frame(
    context: &str,
    payload: &[u8],
    update: Option<RadioWindowUpdate>,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    match update {
        Some(update) => eprintln!(
            "{context}: kind={:?} seq={} credit={} payload={}",
            update.kind,
            update.seq,
            update.credit,
            hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
        ),
        None => eprintln!(
            "{context}: payload={}",
            hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
        ),
    }
}
pub(super) fn maybe_log_raw_uart_router_queue_before(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart queueing {} bytes to router: {}",
        payload.len(),
        hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}
pub(super) fn maybe_log_raw_uart_router_queue_after(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!("raw_uart router accepted {} bytes", payload.len());
}
