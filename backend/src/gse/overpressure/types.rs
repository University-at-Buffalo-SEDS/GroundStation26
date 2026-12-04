//! What the monitor keeps and reports: trust causes, the latch, sensor
//! faults, Valve Board reports, levels and thresholds.
use super::*;

/// Why the tank PT is not trusted, as served in `ox_tank_pt_untrusted_reason`
/// for the tank-source selection and the operator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum UntrustCause {
    /// Station or Valve Board start (or a gap): not yet stable, at 0 psi or
    /// below the floor.
    Startup,
    /// Repeated implausible steps, or the Valve Board reports it disconnected.
    Floating,
    /// NaN, negative or the 2000 psi clamp, or a Valve Board invalid report.
    Invalid,
    /// No fresh reading, or a Valve Board stale report.
    Stale,
    /// One implausible step.
    Implausible,
    /// The Valve Board reports it does not trust the reading ([U]).
    ValveBoardUntrusted,
}
impl UntrustCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "untrusted_startup",
            Self::Floating => "floating",
            Self::Invalid => "invalid",
            Self::Stale => "stale",
            Self::Implausible => "implausible",
            Self::ValveBoardUntrusted => "valve_board_untrusted",
        }
    }
}
/// The Valve Board clamps its conversion to 0..2000 psi: a value at full scale
/// is a clamped (railed) conversion, never a measurement.
pub(crate) const FULL_SCALE_PSI: f32 = 2000.0;

/// A tank reading that can be pressure: finite, not negative, below the clamp.
pub(crate) fn valid_psi(psi: f32) -> bool {
    psi.is_finite() && psi >= 0.0 && psi < FULL_SCALE_PSI
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AbortStage {
    /// Relief only; abort pressure not reached.
    NotRequired,
    /// Main valve commanded open; Abort follows at `until_ms`.
    PilotOpen { until_ms: u64 },
    /// Main valve commanded closed; the Abort is still owed (a Launch was
    /// being saved, or another abort's record or a Clear was). Asked again
    /// at each evaluation; the main valve is never opened again.
    AbortOwed,
    /// Main valve commanded closed and Abort dispatched (or refused).
    Aborted,
}

#[derive(Clone, Debug)]
pub(crate) struct Latch {
    pub(crate) peak_psi: f32,
    pub(crate) threshold_psi: f32,
    pub(crate) at_ms: u64,
    pub(crate) message: String,
    /// False when it tripped after T0: alarm only, nothing commanded.
    pub(crate) relief_commanded: bool,
    pub(crate) abort: AbortStage,
    /// The Actuator Board overpressure abort was queued for this latch.
    pub(crate) ab_abort_sent: bool,
}

/// The valve-board tank pressure made a physically impossible step: most
/// likely the transducer is not connected and the ADC input is floating.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SensorFault {
    pub(crate) from_psi: f32,
    pub(crate) to_psi: f32,
    pub(crate) step_ms: u64,
    pub(crate) at_ms: u64,
    /// Implausible steps since the fault was first raised.
    pub(crate) count: u32,
    pub(super) first_at_ms: u64,
    pub(super) notified_at_ms: Option<u64>,
}
/// The Valve Board enforces the same rules autonomously (fixed 850/950 psi,
/// 3 s; this station's configuration does not change them) and reports them
/// as WARNING text such as "Valve Board overpressure relief: 912 psi [R3]".
/// The tag is the stage (R relief, P main valve open, A Abort, L launch
/// alarm, C acknowledged, F/S/I sensor invalid/stale/implausible, U untrusted
/// reading at relief, not acted on) and the trip number. A live latch is
/// re-announced every second.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoardReport {
    pub(crate) code: char,
    pub(crate) psi: u32,
    pub(crate) trip: u32,
    pub(crate) at_ms: u64,
}
const BOARD_PREFIX: &str = "Valve Board overpressure ";
/// Three missed one-second announcements and more.
pub(super) const BOARD_FRESH_MS: u64 = 5_000;
/// A report already in flight when the operator acknowledged does not relatch.
pub(super) const BOARD_ACK_SETTLE_MS: u64 = 3_000;
/// VALVE_COMMAND that acknowledges the board latch; it never moves a valve and
/// the board accepts it only below its relief pressure.
pub(crate) const BOARD_ACK_COMMAND: u8 = 16;

pub(crate) fn parse_board_report(text: &str) -> Option<(char, u32, u32)> {
    let body = text.strip_prefix(BOARD_PREFIX)?.strip_suffix(']')?;
    let open = body.rfind(" [")?;
    let mut tag = body[open + 2..].chars();
    let code = tag.next().filter(|c| "RPALCFSIU".contains(*c))?;
    let trip = tag.as_str().parse().ok()?;
    let psi = if code == 'S' {
        0
    } else {
        body[..open]
            .rsplit(' ')
            .find(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()))?
            .parse()
            .ok()?
    };
    Some((code, psi, trip))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Level {
    Normal,
    Relief(f32),
    Abort(f32),
    /// An untrusted reading held at or above relief: close the supplies and
    /// tell the operator, nothing else.
    Untrusted(f32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Thresholds {
    pub(crate) relief_psi: f32,
    pub(crate) abort_psi: f32,
    pub(crate) pilot_ms: u64,
}
impl Thresholds {
    /// Invalid settings can never disable protection: fall back to defaults.
    pub(crate) fn from_config(config: &Config) -> Self {
        let of = |config: &Config| Self {
            relief_psi: config.overpressure_relief_psi,
            abort_psi: config.overpressure_abort_psi,
            pilot_ms: config.overpressure_pilot_ms,
        };
        if config.validate_overpressure().is_ok() {
            of(config)
        } else {
            of(&Config::default())
        }
    }
}
