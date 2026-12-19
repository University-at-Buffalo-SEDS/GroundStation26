//! What to send a board for each update kind, by LaunchCore's
//! `docs/seds_package.md` rules, from what the board itself reports.
//!
//! - firmware: the application image linked for the board's target slot (or,
//!   on a delta receiver, the LaunchCore delta);
//! - bootloader: the package's bootloader bundle alone;
//! - full: one bundle with the bootloader and the application for the target
//!   slot; the bootloader updates itself, then starts the new application;
//! - auto: full when the package has a bootloader the board needs and can
//!   take, otherwise firmware, with the reason the bootloader was left out.
use super::package::{Bundle, Image, Source};
use crate::types::Board;
use serde::Serialize;

pub(crate) const RISK_HEADER: &str = "x-firmware-accept-bootloader-risk";
pub(crate) const RISK_VALUE: &str = "single-copy";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    Auto,
    Firmware,
    Bootloader,
    Full,
}

impl UpdateKind {
    pub const CHOICES: [UpdateKind; 3] = [Self::Firmware, Self::Bootloader, Self::Full];
    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "" | "auto" => Some(Self::Auto),
            "firmware" | "application" | "app" => Some(Self::Firmware),
            "bootloader" => Some(Self::Bootloader),
            "full" | "combined" | "full_image" => Some(Self::Full),
            _ => None,
        }
    }
}

/// What the board's OTA receiver said about itself in its STATUS answer.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum Receiver {
    /// 13-byte answers: LaunchCore deltas into the staging area, nothing else.
    Delta { max_patch_size: u32 },
    /// 32-byte answers (H7-Prototype protocol): slot images and bundles.
    Slots(SlotStatus),
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct SlotStatus {
    pub max_chunk: u32,
    pub active_slot: u8,
    /// None while the running image is an unconfirmed trial.
    pub target_slot: Option<u8>,
    pub target_slot_base: Option<u32>,
    pub active_app_version: u32,
    pub bootloader_version: u32,
    /// 0: one bootloader in sector 0; 2: two copies with a first stage.
    pub bootloader_copies: u8,
    /// The running bootloader copy is on trial (not yet confirmed).
    pub bootloader_on_trial: bool,
}

impl SlotStatus {
    pub fn from_raw(raw: &[u8; 32]) -> Self {
        let u32_at = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().expect("4 bytes"));
        let target_slot = (raw[13] != 0xFF).then_some(raw[13]);
        let copies = raw[14];
        Self {
            max_chunk: u32_at(8),
            active_slot: raw[12],
            target_slot,
            target_slot_base: target_slot.map(|_| u32_at(16)),
            active_app_version: u32_at(20),
            bootloader_version: u32_at(24),
            bootloader_copies: if copies & 3 == 0 { 0 } else { 2 },
            bootloader_on_trial: copies & 4 != 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    /// BEGIN_DELTA (13-byte answers).
    Delta,
    /// BEGIN with kind 0 (application image) or 1 (bundle), 32-byte answers.
    Slots { begin_kind: u8 },
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) kind: UpdateKind,
    pub(crate) wire: Wire,
    pub(crate) bytes: Vec<u8>,
    pub(crate) artifact_kind: &'static str,
    pub(crate) app_version: Option<String>,
    pub(crate) bootloader_version: Option<u32>,
    pub(crate) notes: Vec<String>,
}

/// Whether a manifest's board name is this board (`"ValveBoard26"`,
/// `"Valve_Board26"`, `"VB"` and the like).
pub(crate) fn package_is_for(board: Board, name: &str) -> bool {
    let mut normal = name
        .trim()
        .to_ascii_lowercase()
        .replace(['-', '_', ' '], "");
    if let Some(stripped) = normal.strip_suffix("26") {
        normal = stripped.to_string();
    }
    super::parse_board_target(&normal) == Some(board)
}

fn single_copy_warning() -> String {
    "this board has one bootloader: a power loss or reset while the bootloader rewrites itself \
     leaves a board only a debugger (ST-Link) can repair (LaunchCore docs/two_bootloader_copies.md)"
        .to_string()
}

/// Why this bundle's bootloader does not go onto the board, if it does not.
pub(crate) fn bootloader_blocked(bundle: &Bundle, slots: &SlotStatus) -> Option<String> {
    let new = bundle.bootloader_version;
    if new <= slots.bootloader_version {
        return Some(format!(
            "bootloader version {} is installed; the file has version {new}, which is not newer",
            slots.bootloader_version
        ));
    }
    if slots.bootloader_on_trial {
        return Some(
            "the board's running bootloader copy is still on trial; it takes no bootloader update until it is confirmed"
                .into(),
        );
    }
    match (bundle.needs_first_stage(), slots.bootloader_copies != 0) {
        (true, false) => Some(format!(
            "bootloader version {new} runs from RAM and needs two bootloader copies; this board has one \
             (install the first stage once over SWD: LaunchCore docs/two_bootloader_copies.md)"
        )),
        (false, true) => Some(format!(
            "bootloader version {new} is linked for boards with a single bootloader; this board has two copies"
        )),
        _ => None,
    }
}

fn target_image(source: &Source, slots: &SlotStatus) -> Result<Image, String> {
    let base = slots.target_slot_base.ok_or(
        "the board's running firmware is an unconfirmed trial, so it has no slot to write; \
         wait until it confirms itself (or roll it back) and try again",
    )?;
    let image = match source {
        Source::Package(p) => p.image_for_base(base).cloned().ok_or_else(|| {
            format!(
                "the package has no image for the board's target slot at 0x{base:08X} (it has {})",
                p.images
                    .iter()
                    .map(|(s, i)| format!("{s} at 0x{:08X}", i.slot_base))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?,
        Source::Image(i) => i.clone(),
        Source::Bundle(b) => b.app()?.ok_or("this bundle carries only a bootloader")?,
        Source::Delta(_) => unreachable!("deltas never reach a slot receiver"),
    };
    if image.slot_base != base {
        return Err(format!(
            "this image is linked for 0x{:08X} but the board's target slot is at 0x{base:08X}; \
             send the other slot's image or the .seds package",
            image.slot_base
        ));
    }
    Ok(image)
}

/// Only a `.seds` package names its board, so only a package may carry a
/// bootloader onto one: a raw bundle is refused for `bootloader` and `full`.
pub(crate) const RAW_BUNDLE_BOOTLOADER: &str =
    "a raw bundle names no board; only a .seds package naming the board can carry a bootloader";

/// Why a `bootloader` or `full` update is refused for a file that names no board.
pub(crate) fn unnamed_bootloader_refusal(source: &Source, requested: UpdateKind) -> Option<String> {
    (matches!(requested, UpdateKind::Bootloader | UpdateKind::Full)
        && matches!(source, Source::Bundle(_)))
    .then(|| RAW_BUNDLE_BOOTLOADER.to_string())
}

/// Chooses what to send, or says why nothing is sent.
pub(crate) fn plan(
    board: Board,
    source: &Source,
    requested: UpdateKind,
    receiver: &Receiver,
    accept_single_copy_risk: bool,
) -> Result<Plan, String> {
    if let Source::Package(p) = source
        && !package_is_for(board, &p.board)
    {
        return Err(format!(
            "the package is for {}, not {}",
            p.board,
            board.as_str()
        ));
    }
    let (offers_firmware, offers_bootloader) = source.offers();
    match requested {
        UpdateKind::Bootloader if !offers_bootloader => {
            return Err("this file carries no bootloader".into());
        }
        UpdateKind::Full if !(offers_bootloader && offers_firmware) => {
            return Err("a full update needs a file with both a bootloader and firmware".into());
        }
        UpdateKind::Firmware if !offers_firmware => {
            return Err("this file carries only a bootloader".into());
        }
        _ => {}
    }
    if let Some(why) = unnamed_bootloader_refusal(source, requested) {
        return Err(why);
    }
    let slots = match receiver {
        Receiver::Delta { .. } => return plan_delta(source, requested),
        Receiver::Slots(slots) => slots,
    };
    if matches!(source, Source::Delta(_)) {
        return Err(
            "this board's receiver takes slot images and bundles, not deltas; upload the board's .seds package"
                .into(),
        );
    }
    let mut notes = Vec::new();
    let bundle = source.bundle();
    let kind = match requested {
        UpdateKind::Auto => {
            let skip = match bundle {
                None => None,
                // Only a package names its board; a raw bundle's bootloader
                // never goes.
                Some(_) if !matches!(source, Source::Package(_)) => {
                    Some(RAW_BUNDLE_BOOTLOADER.to_string())
                }
                Some(b) => bootloader_blocked(b, slots).or_else(|| {
                    (slots.bootloader_copies == 0 && !accept_single_copy_risk).then(|| {
                        format!(
                            "{}; it is sent only when asked for with {RISK_HEADER}: {RISK_VALUE}",
                            single_copy_warning()
                        )
                    })
                }),
            };
            match (bundle, skip, offers_firmware) {
                (Some(_), None, true) => UpdateKind::Full,
                (Some(_), None, false) => UpdateKind::Bootloader,
                (Some(_), Some(why), true) => {
                    notes.push(format!("bootloader left out: {why}"));
                    UpdateKind::Firmware
                }
                (Some(_), Some(why), false) => return Err(why),
                (None, _, _) => UpdateKind::Firmware,
            }
        }
        explicit => explicit,
    };
    if matches!(kind, UpdateKind::Bootloader | UpdateKind::Full) {
        let b = bundle.expect("offers() checked the bootloader");
        if let Some(why) = bootloader_blocked(b, slots) {
            return Err(why);
        }
        if slots.bootloader_copies == 0 {
            if !accept_single_copy_risk {
                return Err(format!(
                    "refused: {}. To go ahead anyway, repeat the request with {RISK_HEADER}: {RISK_VALUE}",
                    single_copy_warning()
                ));
            }
            notes.push(format!("accepted risk: {}", single_copy_warning()));
        }
    }
    let (bytes, artifact_kind, app_version, bootloader_version, begin_kind) = match kind {
        UpdateKind::Firmware => {
            let image = target_image(source, slots)?;
            (
                image.bytes,
                "launchcore_image",
                Some(image.version),
                None,
                0,
            )
        }
        UpdateKind::Bootloader => {
            let b = bundle.expect("checked").with_app(None)?;
            let version = b.bootloader_version;
            (
                b.bytes,
                "launchcore_bundle_bootloader",
                None,
                Some(version),
                1,
            )
        }
        UpdateKind::Full => {
            let image = target_image(source, slots)?;
            let b = bundle.expect("checked").with_app(Some(&image))?;
            let version = b.bootloader_version;
            (
                b.bytes,
                "launchcore_bundle_full",
                Some(image.version),
                Some(version),
                1,
            )
        }
        UpdateKind::Auto => unreachable!("auto resolved above"),
    };
    Ok(Plan {
        kind,
        wire: Wire::Slots { begin_kind },
        bytes,
        artifact_kind,
        app_version,
        bootloader_version,
        notes,
    })
}

const DELTA_ONLY: &str =
    "this board's OTA receiver takes LaunchCore deltas only (firmware updates)";

fn plan_delta(source: &Source, requested: UpdateKind) -> Result<Plan, String> {
    match (source, requested) {
        (Source::Delta(bytes), UpdateKind::Auto | UpdateKind::Firmware) => Ok(Plan {
            kind: UpdateKind::Firmware,
            wire: Wire::Delta,
            bytes: bytes.clone(),
            artifact_kind: "launchcore_delta",
            app_version: None,
            bootloader_version: None,
            notes: Vec::new(),
        }),
        (Source::Delta(_), _) => Err("a delta carries firmware only".into()),
        (Source::Image(_), UpdateKind::Auto | UpdateKind::Firmware) => Err(format!(
            "this .seds file is a full-image recovery artifact; {DELTA_ONLY}, and the current board \
             workflow for a full image requires UART bootloader recovery"
        )),
        (_, UpdateKind::Bootloader | UpdateKind::Full) => Err(format!(
            "{DELTA_ONLY}; bootloader and full updates need board firmware with a LaunchCore bundle \
             receiver and a bootloader staging area"
        )),
        _ => Err(format!(
            "{DELTA_ONLY}; upload the delta .seds from the board build for a firmware update"
        )),
    }
}

/// One update kind's availability for a board, for the UI.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KindAvailability {
    pub kind: UpdateKind,
    /// `available`, `needs_acknowledgement` (send the risk header),
    /// `unavailable` or `unknown` (probe the board first).
    pub state: &'static str,
    pub reason: Option<String>,
}

fn avail(kind: UpdateKind, state: &'static str, reason: Option<String>) -> KindAvailability {
    KindAvailability {
        kind,
        state,
        reason,
    }
}

/// Availability of each kind from the board's last STATUS answer (and, with
/// a file, from what the file holds).
pub(crate) fn kinds(
    board: Board,
    receiver: Option<&Receiver>,
    source: Option<&Source>,
) -> Vec<KindAvailability> {
    UpdateKind::CHOICES
        .iter()
        .map(|&kind| kind_availability(board, kind, receiver, source))
        .collect()
}

fn kind_availability(
    board: Board,
    kind: UpdateKind,
    receiver: Option<&Receiver>,
    source: Option<&Source>,
) -> KindAvailability {
    if !super::supports_live_ota(board) {
        return avail(
            kind,
            "unavailable",
            Some("current board firmware does not implement the live SEDSnet OTA receiver".into()),
        );
    }
    let Some(receiver) = receiver else {
        return match (kind, source) {
            (UpdateKind::Firmware, None | Some(Source::Delta(_))) => avail(kind, "available", None),
            _ => avail(
                kind,
                "unknown",
                Some("probe the board first: its receiver has not said what it takes".into()),
            ),
        };
    };
    let Some(source) = source else {
        return match (receiver, kind) {
            (Receiver::Delta { .. }, UpdateKind::Firmware) => avail(kind, "available", None),
            (Receiver::Delta { .. }, _) => avail(
                kind,
                "unavailable",
                Some(format!(
                    "{DELTA_ONLY}; bootloader and full updates need board firmware with a LaunchCore bundle receiver"
                )),
            ),
            (Receiver::Slots(s), UpdateKind::Firmware) if s.target_slot.is_none() => avail(
                kind,
                "unavailable",
                Some("the running firmware is an unconfirmed trial; no slot can be written yet".into()),
            ),
            (Receiver::Slots(_), UpdateKind::Firmware) => avail(kind, "available", None),
            (Receiver::Slots(s), _) if s.bootloader_on_trial => avail(
                kind,
                "unavailable",
                Some("the running bootloader copy is on trial; no bootloader update until it is confirmed".into()),
            ),
            (Receiver::Slots(s), UpdateKind::Full) if s.target_slot.is_none() => avail(
                kind,
                "unavailable",
                Some("the running firmware is an unconfirmed trial; no slot can be written yet".into()),
            ),
            (Receiver::Slots(s), _) if s.bootloader_copies == 0 => avail(
                kind,
                "needs_acknowledgement",
                Some(single_copy_warning()),
            ),
            (Receiver::Slots(_), _) => avail(kind, "available", None),
        };
    };
    match plan(board, source, kind, receiver, false) {
        Ok(_) => avail(kind, "available", None),
        Err(reason) => match plan(board, source, kind, receiver, true) {
            Ok(_) => avail(kind, "needs_acknowledgement", Some(reason)),
            Err(reason) => avail(kind, "unavailable", Some(reason)),
        },
    }
}
