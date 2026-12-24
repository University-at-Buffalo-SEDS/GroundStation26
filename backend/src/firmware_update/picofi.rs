//! Pico-Fi bridge firmware updates (Pico-Fi `OTA.md`, "Update protocol").
//!
//! The station sends a signed `.pfw` bundle down the Pico-Fi TCP bridge link
//! as `B6 4F` update frames, beside the bridge data (`picofi_ota_port.rs`),
//! whichever side opened the connection. An upload ends with the update
//! staged on the Pico; only an explicit Install restarts it. Uploads resume:
//! after a reconnect, or in a later job with the same bundle, BEGIN answers
//! with the bytes the Pico already holds.
//!
//! Rules, mirroring the board OTA flow: one OTA job or probe at a time; the
//! OTA gate (`gate.rs`: Startup/Idle only, no launch clock, no pending Launch,
//! no fill/launch or GSE sequence, ...) is checked at admission, before every
//! chunk, before END, and before Install. Abort, Confirm and Cancel are never
//! gated. Nothing here touches the ABORT or Launch paths: those are bridge
//! data, which the socket worker always sends before an update frame.
//!
//! Install takes the bridge, and every board behind it, away from the station.
//! Right before INSTALL every Valve and Actuator Board in the topology must
//! confirm by its own state that it is at rest (the link hold,
//! `crate::link_hold`); INSTALL goes only once every one of them holds.
use super::{
    FirmwareUpdatePhase, FirmwareUpdateStatus, MANAGER, OtaGate, TransferLease, gate, now_ms,
    run_owned_transfer,
};
use crate::comms::{PicoFiFailed, PicoFiOtaPort as OtaPort, PicoFiPortError as PortError};
pub(crate) use crate::link_hold::Holder as LinkHold;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

pub const TARGET: &str = "PICOFI";
pub const LABEL: &str = "Pico-Fi";
pub const ARTIFACT: &str = "picofi_bundle";
pub const HEADER_LEN: usize = 128;
/// The ACTIVE slot (Pico-Fi `README.md`, flash layout).
pub const MAX_IMAGE: usize = 512 * 1024;
pub const CHUNK: usize = 1024;

pub(crate) const OP_BEGIN: u8 = 0x01;
pub(crate) const OP_CHUNK: u8 = 0x02;
pub(crate) const OP_END: u8 = 0x03;
pub(crate) const OP_STATUS: u8 = 0x04;
pub(crate) const OP_INSTALL: u8 = 0x05;
pub(crate) const OP_ABORT: u8 = 0x06;
pub(crate) const OP_CONFIRM: u8 = 0x07;

pub(crate) const CODE_OK: u8 = 0;
pub(crate) const CODE_OUT_OF_ORDER: u8 = 5;
pub(crate) const CODE_INCOMPLETE: u8 = 7;
pub(crate) const CODE_NO_SESSION: u8 = 9;

pub(crate) const PHASE_STAGED: u8 = 2;

#[cfg(not(test))]
mod timing {
    use std::time::Duration;
    pub const REPLY: Duration = Duration::from_secs(5);
    /// END and INSTALL check the signature over up to 512 KiB first.
    pub const VERIFY: Duration = Duration::from_secs(60);
    /// How long a job waits for the link to come back before it gives up.
    pub const RECONNECT: Duration = Duration::from_secs(60);
}
#[cfg(test)]
mod timing {
    use std::time::Duration;
    pub const REPLY: Duration = Duration::from_millis(400);
    pub const VERIFY: Duration = Duration::from_secs(2);
    pub const RECONNECT: Duration = Duration::from_secs(5);
}
/// Resends of one request after a lost reply.
const RESENDS: u32 = 3;
/// Reconnects one upload rides out before it fails.
const RECONNECTS: u32 = 8;

/// The Pico's answer to a request (`OTA.md`, "Replies").
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PicoFiStatus {
    /// The request this answers (`begin`, `chunk`, `end`, `status`, ...).
    pub request: &'static str,
    pub code: u8,
    /// `ok`, `busy`, `bad header`, ... (`OTA.md` result codes).
    pub result: &'static str,
    /// `idle`, `receiving`, `staged`, `failed` or `installing`.
    pub phase: &'static str,
    pub received: u32,
    pub total: u32,
    /// The bundle being received or staged.
    pub version: String,
    pub on_trial: bool,
    pub reverted: bool,
    pub no_bootloader: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Reply {
    pub(crate) code: u8,
    pub(crate) phase: u8,
    pub(crate) received: u32,
    pub(crate) total: u32,
    pub(crate) status: PicoFiStatus,
}

fn op_name(op: u8) -> &'static str {
    match op {
        OP_BEGIN => "begin",
        OP_CHUNK => "chunk",
        OP_END => "end",
        OP_STATUS => "status",
        OP_INSTALL => "install",
        OP_ABORT => "abort",
        OP_CONFIRM => "confirm",
        _ => "unknown",
    }
}

pub(crate) fn code_name(code: u8) -> &'static str {
    match code {
        0 => "ok",
        1 => "busy",
        2 => "bad header",
        3 => "wrong key",
        4 => "too large",
        5 => "out of order",
        6 => "too much data",
        7 => "incomplete",
        8 => "bad signature",
        9 => "no session",
        10 => "flash error",
        11 => "not staged",
        12 => "no bootloader",
        13 => "no key",
        14 => "on trial",
        15 => "bad request",
        16 => "installing",
        17 => "not on trial",
        18 => "wrong role",
        _ => "unknown",
    }
}

fn phase_name(phase: u8) -> &'static str {
    match phase {
        0 => "idle",
        1 => "receiving",
        2 => "staged",
        3 => "failed",
        4 => "installing",
        _ => "unknown",
    }
}

fn ascii(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| {
            if b.is_ascii_graphic() || *b == b' ' {
                *b as char
            } else {
                '?'
            }
        })
        .collect()
}

pub(crate) fn parse_reply(bytes: &[u8]) -> Result<Reply, String> {
    if bytes.len() < 30 || bytes[0] & 0x80 == 0 {
        return Err(format!("invalid Pico-Fi reply ({} bytes)", bytes.len()));
    }
    let n = bytes[29] as usize;
    if n > 80 || bytes.len() != 30 + n {
        return Err("invalid Pico-Fi reply message length".into());
    }
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().expect("4 bytes"));
    let (code, phase, flags) = (bytes[2], bytes[3], bytes[28]);
    let (received, total) = (u32_at(4), u32_at(8));
    Ok(Reply {
        code,
        phase,
        received,
        total,
        status: PicoFiStatus {
            request: op_name(bytes[0] & 0x7f),
            code,
            result: code_name(code),
            phase: phase_name(phase),
            received,
            total,
            version: ascii(&bytes[12..28]),
            on_trial: flags & 1 != 0,
            reverted: flags & 2 != 0,
            no_bootloader: flags & 4 != 0,
            message: ascii(&bytes[30..]),
        },
    })
}

/// A signed `.pfw` bundle (`OTA.md`, "Bundle format"). The Pico checks the
/// signature; the station checks the shape so a wrong file fails at once.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub header: [u8; HEADER_LEN],
    pub image: Vec<u8>,
    pub version: String,
    pub role: String,
}

pub fn parse_bundle(bytes: &[u8]) -> Result<Bundle, String> {
    if bytes.len() < HEADER_LEN {
        return Err("the file is too short for a Pico-Fi bundle header".into());
    }
    if &bytes[..4] != b"PFFW" {
        return Err("the file is not a Pico-Fi bundle (no PFFW magic)".into());
    }
    if bytes[4] != 1 {
        return Err(format!("unknown Pico-Fi bundle format {}", bytes[4]));
    }
    let len = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")) as usize;
    if len == 0 || len > MAX_IMAGE {
        return Err(format!(
            "the bundle image is {len} bytes; a Pico-Fi takes 1 to {MAX_IMAGE}"
        ));
    }
    if bytes.len() != HEADER_LEN + len {
        return Err(format!(
            "the bundle is {} bytes; its header says {}",
            bytes.len(),
            HEADER_LEN + len
        ));
    }
    Ok(Bundle {
        header: bytes[..HEADER_LEN].try_into().expect("header"),
        image: bytes[HEADER_LEN..].to_vec(),
        version: ascii(&bytes[12..28]),
        role: ascii(&bytes[96..120]),
    })
}

/// `picofi`, `pico-fi`, `PICOFI` ...
pub fn is_target(raw: &str) -> bool {
    let n = raw.trim().to_ascii_lowercase().replace(['-', '_', ' '], "");
    n == "picofi" || n == "pico"
}

pub fn validate_filename(filename: &str) -> Result<String, String> {
    if filename.trim().is_empty() {
        return Err("firmware filename is required".into());
    }
    let name = super::sanitize_filename(filename);
    if !name.to_ascii_lowercase().ends_with(".pfw") {
        return Err("Pico-Fi firmware must be a signed .pfw bundle".into());
    }
    Ok(name)
}

static LAST: LazyLock<Mutex<Option<(PicoFiStatus, u64)>>> = LazyLock::new(|| Mutex::new(None));

fn remember(status: &PicoFiStatus) {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((status.clone(), now_ms()));
}

/// The Pico's last answer and when it came (ms since the epoch).
pub fn last_status() -> Option<(PicoFiStatus, u64)> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

static SEQ: AtomicU8 = AtomicU8::new(0);

/// One request and its reply; every answer is remembered for the status API.
pub(crate) async fn request(
    port: &OtaPort,
    op: u8,
    payload: &[u8],
    limit: Duration,
) -> Result<Reply, PortError> {
    request_tracked(port, op, payload, limit)
        .await
        .map_err(|failed| failed.error)
}

/// `request`, also saying whether a failed request may have reached the Pico.
async fn request_tracked(
    port: &OtaPort,
    op: u8,
    payload: &[u8],
    limit: Duration,
) -> Result<Reply, PicoFiFailed> {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut bytes = Vec::with_capacity(2 + payload.len());
    bytes.extend_from_slice(&[op, seq]);
    bytes.extend_from_slice(payload);
    let raw = port.exchange_tracked(&bytes, limit).await?;
    // A reply came, so the request went out.
    let reply = parse_reply(&raw).map_err(|_| PicoFiFailed {
        error: PortError::Invalid,
        may_have_gone_out: true,
    })?;
    remember(&reply.status);
    Ok(reply)
}

/// What a failed INSTALL means for the holds: `true` to cancel them (INSTALL
/// provably never went out, the Pico keeps running), and the job's message.
fn install_failure(failed: &PicoFiFailed) -> (bool, String) {
    if failed.may_have_gone_out {
        (
            false,
            format!(
                "{}; the Pico-Fi may be restarting. Probe it once the bridge link is back.",
                port_error(failed.error.clone())
            ),
        )
    } else {
        (
            true,
            format!(
                "{}; INSTALL was not sent: Install did not happen and the Pico-Fi keeps running its firmware",
                port_error(failed.error.clone())
            ),
        )
    }
}

/// A request resent after a lost reply (safe for STATUS, BEGIN and CHUNK).
async fn request_resending(
    port: &OtaPort,
    op: u8,
    payload: &[u8],
    limit: Duration,
) -> Result<Reply, PortError> {
    let mut tries = 0;
    loop {
        match request(port, op, payload, limit).await {
            Err(PortError::Timeout | PortError::Withdrawn) if tries < RESENDS => tries += 1,
            other => return other,
        }
    }
}

fn refusal_text(what: &str, reply: &Reply) -> String {
    let detail = if reply.status.message.is_empty() || reply.status.message == reply.status.result {
        String::new()
    } else {
        format!(": {}", reply.status.message)
    };
    format!(
        "the Pico-Fi refused {what}: {} (code {}){detail}",
        reply.status.result, reply.code
    )
}

/// One Pico-Fi job's handle.
pub(crate) struct PicoJob {
    pub(crate) id: u64,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) gate: OtaGate,
    pub(crate) port: Arc<OtaPort>,
}

fn port_error(error: PortError) -> String {
    error.to_string()
}

async fn gate_refusal(gate: &OtaGate) -> Option<String> {
    gate::refusal(gate).await
}

/// Starts an upload of `bytes` (a `.pfw` bundle). It ends `staged`.
pub(crate) async fn start_upload(
    port: Arc<OtaPort>,
    filename: &str,
    bytes: Vec<u8>,
    gate: OtaGate,
) -> Result<FirmwareUpdateStatus, String> {
    let filename = validate_filename(filename)?;
    let bundle = parse_bundle(&bytes)?;
    if let Some(reason) = gate_refusal(&gate).await {
        return Err(format!("firmware update refused: {reason}"));
    }
    if !port.connected() {
        return Err(format!(
            "the Pico-Fi is not present on the bridge link ({})",
            port.label()
        ));
    }
    let (id, cancel, lease) = admit(filename, bundle.image.len())?;
    MANAGER.amend(id, |status| {
        status.app_version = Some(bundle.version.clone());
        status.notes.push(format!("bundle role {}", bundle.role));
        status.notes.push(format!("bridge link {}", port.label()));
    });
    let status = MANAGER.get(id).expect("new Pico-Fi job");
    let job = PicoJob {
        id,
        cancel,
        gate,
        port,
    };
    tokio::spawn(run_owned_transfer(lease, run_upload(job, bundle)));
    Ok(status)
}

fn admit(filename: String, total: usize) -> Result<(u64, Arc<AtomicBool>, TransferLease), String> {
    let (id, cancel, lease) = MANAGER.create_named_job(TARGET, LABEL, filename, total)?;
    MANAGER.amend(id, |status| {
        status.artifact_kind = ARTIFACT;
        status.update_kind = super::UpdateKind::Firmware;
        status.selected_kind = Some(super::UpdateKind::Firmware);
        status.protocol = Some("picofi");
    });
    Ok((id, cancel, lease))
}

enum Stop {
    Refused(String),
    Failed(String),
}

pub(crate) async fn run_upload(job: PicoJob, bundle: Bundle) {
    let result = upload(&job, &bundle).await;
    let sent = MANAGER.get(job.id).map_or(0, |s| s.bytes_sent);
    let (phase, message) = match result {
        Ok(()) => return,
        Err(_) if job.cancel.load(Ordering::Relaxed) => {
            // The operator's cancel discards the Pico's copy (ABORT).
            let abort = request(&job.port, OP_ABORT, &[], timing::REPLY).await;
            let told = match abort {
                Ok(reply) if reply.code == CODE_OK => "the Pico-Fi discarded the upload",
                Ok(_) => "the Pico-Fi did not confirm the ABORT; check with a probe",
                Err(_) => "the ABORT got no reply; check with a probe",
            };
            (
                FirmwareUpdatePhase::Cancelled,
                format!("firmware update cancelled; {told}"),
            )
        }
        Err(Stop::Refused(m)) => (FirmwareUpdatePhase::Refused, m),
        Err(Stop::Failed(m)) => (FirmwareUpdatePhase::Failed, m),
    };
    MANAGER.update(job.id, phase, sent, None, message);
}

fn keeps(received: u32) -> String {
    format!(
        "The Pico-Fi keeps the {received} bytes it has; upload the same bundle again to resume."
    )
}

async fn upload(job: &PicoJob, bundle: &Bundle) -> Result<(), Stop> {
    let id = job.id;
    let total = bundle.image.len();
    let mut received = 0_u32;
    let mut reconnects = 0;
    let mut first = true;
    'session: loop {
        if job.cancel.load(Ordering::Relaxed) {
            return Err(Stop::Failed("cancelled".into()));
        }
        if !first {
            reconnects += 1;
            MANAGER.update(
                id,
                FirmwareUpdatePhase::Connecting,
                received as usize,
                None,
                "the bridge link dropped; waiting for the Pico-Fi to reconnect",
            );
            if reconnects > RECONNECTS || !job.port.wait_connected(timing::RECONNECT).await {
                return Err(Stop::Failed(format!(
                    "the Pico-Fi bridge link did not come back. {}",
                    keeps(received)
                )));
            }
        }
        if let Some(reason) = gate_refusal(&job.gate).await {
            let text = format!("stopped: {reason}.");
            return Err(if first {
                Stop::Refused(text)
            } else {
                Stop::Failed(format!("{text} {}", keeps(received)))
            });
        }
        MANAGER.update(
            id,
            FirmwareUpdatePhase::Beginning,
            received as usize,
            None,
            "BEGIN: asking the Pico-Fi where to start",
        );
        let begin =
            match request_resending(&job.port, OP_BEGIN, &bundle.header, timing::REPLY).await {
                Ok(reply) => reply,
                Err(PortError::Reconnected | PortError::NotConnected) => {
                    first = false;
                    continue 'session;
                }
                Err(error) => return Err(Stop::Failed(port_error(error))),
            };
        if begin.code != CODE_OK {
            let text = refusal_text("BEGIN", &begin);
            return Err(if first {
                Stop::Refused(text)
            } else {
                Stop::Failed(text)
            });
        }
        if begin.total as usize != total {
            return Err(Stop::Failed(format!(
                "the Pico-Fi took a bundle of {} bytes; this one has {total}",
                begin.total
            )));
        }
        received = begin.received.min(total as u32);
        if first && received > 0 {
            MANAGER.amend(id, |s| {
                s.notes.push(format!("resumed at byte {received}"));
            });
        } else if !first {
            MANAGER.amend(id, |s| {
                s.notes
                    .push(format!("reconnected; resumed at byte {received}"));
            });
        }
        first = false;
        MANAGER.update(
            id,
            FirmwareUpdatePhase::Transferring,
            received as usize,
            None,
            format!("transferring {received}/{total} bytes"),
        );
        loop {
            // CHUNKs from `received`, in order.
            while (received as usize) < total {
                if job.cancel.load(Ordering::Relaxed) {
                    return Err(Stop::Failed("cancelled".into()));
                }
                if let Some(reason) = gate_refusal(&job.gate).await {
                    return Err(Stop::Failed(format!(
                        "stopped: {reason}. {}",
                        keeps(received)
                    )));
                }
                let start = received as usize;
                let end = (start + CHUNK).min(total);
                let mut payload = Vec::with_capacity(4 + end - start);
                payload.extend_from_slice(&received.to_le_bytes());
                payload.extend_from_slice(&bundle.image[start..end]);
                let reply =
                    match request_resending(&job.port, OP_CHUNK, &payload, timing::REPLY).await {
                        Ok(reply) => reply,
                        Err(PortError::Reconnected | PortError::NotConnected) => {
                            continue 'session;
                        }
                        Err(error) => {
                            return Err(Stop::Failed(format!(
                                "{}. {}",
                                port_error(error),
                                keeps(received)
                            )));
                        }
                    };
                match reply.code {
                    CODE_OK | CODE_OUT_OF_ORDER => received = reply.received.min(total as u32),
                    _ => return Err(Stop::Failed(refusal_text("a CHUNK", &reply))),
                }
                MANAGER.update(
                    id,
                    FirmwareUpdatePhase::Transferring,
                    received as usize,
                    None,
                    format!("transferred {received}/{total} bytes"),
                );
            }
            if job.cancel.load(Ordering::Relaxed) {
                return Err(Stop::Failed("cancelled".into()));
            }
            if let Some(reason) = gate_refusal(&job.gate).await {
                return Err(Stop::Failed(format!(
                    "stopped: {reason}. {}",
                    keeps(received)
                )));
            }
            MANAGER.update(
                id,
                FirmwareUpdatePhase::Finishing,
                received as usize,
                None,
                "END: the Pico-Fi checks the signature",
            );
            let end = match request(&job.port, OP_END, &[], timing::VERIFY).await {
                Ok(reply) => reply,
                Err(PortError::Reconnected | PortError::NotConnected) => continue 'session,
                // A lost END reply (or END never sent): STATUS says whether it staged.
                Err(PortError::Timeout | PortError::Withdrawn) => {
                    match request_resending(&job.port, OP_STATUS, &[], timing::REPLY).await {
                        Ok(reply) => reply,
                        Err(PortError::Reconnected | PortError::NotConnected) => {
                            continue 'session;
                        }
                        Err(error) => return Err(Stop::Failed(port_error(error))),
                    }
                }
                Err(error) => return Err(Stop::Failed(port_error(error))),
            };
            let staged = end.phase == PHASE_STAGED && end.received as usize == total;
            if (end.code == CODE_OK || end.code == CODE_NO_SESSION) && staged {
                let message = format!(
                    "staged {} on the Pico-Fi; it keeps running the old firmware until Install",
                    end.status.version
                );
                MANAGER.amend(id, |s| s.picofi = Some(end.status.clone()));
                MANAGER.update(id, FirmwareUpdatePhase::Staged, total, None, message);
                return Ok(());
            }
            if end.code == CODE_INCOMPLETE {
                received = end.received.min(total as u32);
                continue;
            }
            if end.code == CODE_NO_SESSION {
                // Another source or a timeout ended the session: begin again.
                continue 'session;
            }
            MANAGER.amend(id, |s| s.picofi = Some(end.status.clone()));
            return Err(Stop::Failed(refusal_text("END", &end)));
        }
    }
}

/// Install with no board to hold (tests; the route uses `install_holding`).
#[cfg(test)]
pub(crate) async fn install(
    port: Arc<OtaPort>,
    gate: OtaGate,
) -> Result<FirmwareUpdateStatus, String> {
    install_holding(port, gate, LinkHold::none()).await
}

/// Install: refused unless the gate allows OTA (the same rules as board
/// updates), the Pico reports a staged update and every connected board with a
/// link-loss abort holds it (`crate::link_hold`). Runs to the Pico's reply.
pub(crate) async fn install_holding(
    port: Arc<OtaPort>,
    gate: OtaGate,
    holds: LinkHold,
) -> Result<FirmwareUpdateStatus, String> {
    if let Some(reason) = gate_refusal(&gate).await {
        return Err(format!("install refused: {reason}"));
    }
    if !port.connected() {
        return Err(format!(
            "the Pico-Fi is not present on the bridge link ({})",
            port.label()
        ));
    }
    let (id, cancel, lease) = admit("install".into(), 0)?;
    let job = PicoJob {
        id,
        cancel,
        gate,
        port,
    };
    run_owned_transfer(lease, run_install(&job, &holds)).await;
    Ok(MANAGER.get(id).expect("Pico-Fi install job"))
}

/// What an Install does to the link, for the job message.
pub const INSTALL_NOTICE: &str = "The Pico-Fi restarts in about 0.5 s and the bootloader swaps the firmware (estimated 20 to 60 s, not measured); the bridge link and every board behind it are away from the station until the new firmware reconnects. Every Valve and Actuator Board confirmed it is at rest (where it does not trip on a link loss) and holds that confirmation until the link returns, for at most 20 minutes. The new firmware runs on trial and confirms itself once it has booted and is responsive; otherwise the bootloader rolls back.";

async fn run_install(job: &PicoJob, holds: &LinkHold) {
    let id = job.id;
    let (phase, message) = match install_inner(job, holds).await {
        Ok(version) => (
            FirmwareUpdatePhase::PreparedRebootUnverified,
            format!("the Pico-Fi accepted Install of {version}. {INSTALL_NOTICE}"),
        ),
        Err(Stop::Refused(m)) => (FirmwareUpdatePhase::Refused, m),
        Err(Stop::Failed(m)) => (FirmwareUpdatePhase::Failed, m),
    };
    MANAGER.update(id, phase, 0, None, message);
}

async fn install_inner(job: &PicoJob, holds: &LinkHold) -> Result<String, Stop> {
    MANAGER.update(
        job.id,
        FirmwareUpdatePhase::Connecting,
        0,
        None,
        "asking the Pico-Fi for its staged update",
    );
    let status = request_resending(&job.port, OP_STATUS, &[], timing::REPLY)
        .await
        .map_err(|e| Stop::Failed(port_error(e)))?;
    MANAGER.amend(job.id, |s| {
        s.picofi = Some(status.status.clone());
        s.app_version = Some(status.status.version.clone());
    });
    if status.phase != PHASE_STAGED {
        return Err(Stop::Refused(format!(
            "install refused: the Pico-Fi has no staged update (phase {})",
            status.status.phase
        )));
    }
    // Checked again right before the request that restarts the Pico.
    if let Some(reason) = gate_refusal(&job.gate).await {
        return Err(Stop::Refused(format!("install refused: {reason}")));
    }
    if job.cancel.load(Ordering::Relaxed) {
        return Err(Stop::Refused("install cancelled before it was sent".into()));
    }
    // The boards behind the bridge confirm they are at rest, each by its
    // own judgement that it is at rest; any refusal or silence refuses here.
    MANAGER.update(
        job.id,
        FirmwareUpdatePhase::Connecting,
        0,
        None,
        "asking the Valve and Actuator Boards to confirm they are at rest (link hold)",
    );
    let held = holds
        .hold()
        .await
        .map_err(|reason| Stop::Refused(format!("install refused: {reason}")))?;
    MANAGER.amend(job.id, |s| s.notes.extend(holds.notes(&held)));
    // The holds twice 200 ms apart, then the gate, right before the restart.
    let last = match holds.confirm(&held).await {
        Err(reason) => Err(reason),
        Ok(()) => gate_refusal(&job.gate).await.map_or(Ok(()), Err),
    };
    if let Err(reason) = last {
        holds.cancel(&held);
        return Err(Stop::Refused(format!("install refused: {reason}")));
    }
    if job.cancel.load(Ordering::Relaxed) {
        holds.cancel(&held);
        return Err(Stop::Refused("install cancelled before it was sent".into()));
    }
    MANAGER.update(
        job.id,
        FirmwareUpdatePhase::Finishing,
        0,
        None,
        "INSTALL: the Pico-Fi checks the stored image again",
    );
    // Never resent: a lost reply may mean the Pico is already restarting.
    // The holds stay then: each board ends its own when the link returns.
    // An INSTALL that provably never went out (no session, or withdrawn from
    // the queue unclaimed) leaves the Pico running: the holds are cancelled.
    let reply = match request_tracked(&job.port, OP_INSTALL, &[], timing::VERIFY).await {
        Ok(reply) => reply,
        Err(failed) => {
            let (cancel, message) = install_failure(&failed);
            if cancel {
                holds.cancel(&held);
            }
            return Err(Stop::Failed(message));
        }
    };
    MANAGER.amend(job.id, |s| s.picofi = Some(reply.status.clone()));
    if reply.code != CODE_OK {
        holds.cancel(&held);
        return Err(Stop::Refused(refusal_text("Install", &reply)));
    }
    Ok(reply.status.version)
}

/// STATUS only (a probe): gated and exclusive like a board probe.
pub(crate) async fn probe(port: Arc<OtaPort>, gate: OtaGate) -> Result<PicoFiStatus, String> {
    if let Some(reason) = gate_refusal(&gate).await {
        return Err(format!("probe refused: {reason}"));
    }
    if !port.connected() {
        return Err(format!(
            "the Pico-Fi is not present on the bridge link ({})",
            port.label()
        ));
    }
    let lease = MANAGER.begin_probe()?;
    let _probing = super::ProbeGuard;
    let reply = run_owned_transfer(lease, async {
        request_resending(&port, OP_STATUS, &[], timing::REPLY).await
    })
    .await
    .map_err(|e| format!("probe failed: {e}"))?;
    Ok(reply.status)
}

/// ABORT (discard the upload or the staged update) or CONFIRM (confirm a
/// firmware on trial). Never gated. An ABORT while an upload job runs
/// cancels that job, which sends the ABORT itself before its next request.
pub(crate) async fn simple(port: Arc<OtaPort>, op: u8) -> Result<PicoFiStatus, String> {
    if op == OP_ABORT
        && let Some(job) = MANAGER
            .list()
            .into_iter()
            .find(|s| s.board == TARGET && s.phase.is_active())
    {
        MANAGER.cancel(job.id)?;
        // The job sends ABORT before its next request and ends cancelled.
        for _ in 0..(timing::VERIFY.as_millis() / 20 + 1) {
            if MANAGER.get(job.id).is_none_or(|s| !s.phase.is_active()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        return last_status()
            .map(|(status, _)| status)
            .ok_or_else(|| "the Pico-Fi did not answer the ABORT".into());
    }
    if !port.connected() {
        return Err(format!(
            "the Pico-Fi is not present on the bridge link ({})",
            port.label()
        ));
    }
    let what = if op == OP_ABORT { "ABORT" } else { "CONFIRM" };
    let reply = request_resending(&port, op, &[], timing::REPLY)
        .await
        .map_err(|e| format!("{what} failed: {e}"))?;
    if reply.code != CODE_OK {
        return Err(refusal_text(what, &reply));
    }
    Ok(reply.status)
}
