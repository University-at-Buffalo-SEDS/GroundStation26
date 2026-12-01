//! Check the attached RFD900x ASYNC modem against the selected RFD profile.
//!
//! Runs once when the AV-bay radio is first opened, and again only on an
//! explicit operator request. It never runs in a flight state or while a
//! launch or sequence is active, and it never loops.
//!
//! Behaviour follows RFDesign's "RFD900x Asynchronous User Manual" V1.1
//! (files.rfdesign.com.au/Files/documents/RFD900x Asynchronous User Manual V1.1.pdf):
//! * command mode is `+++` after at least one second without host data (p. 5);
//!   while in command mode the modem stops passing received air data (p. 5);
//! * a change is `ATSn=X`, then `AT&W`, then `ATZ` to reboot (p. 5);
//! * `ATI5` lists every user-settable EEPROM parameter (p. 5);
//! * RT (remote) commands are not supported (pp. 4-5), so each station can
//!   check only its own modem;
//! * S2 (air rate), S9 (net ID), S14-S17 and S19 must match on every node
//!   (Table 3-2). Changing them on one node alone drops the link, so they are
//!   reported, never written.
//!
//! The 4.03 register map is unpublished. A register is written only when
//! `ATI5` names it as expected, or when the identity and readback values
//! fingerprint the V1.1 map. EEPROM is written only when a value differs,
//! at most once per check and a bounded number of times per process.
use crate::comms_config::{CommsLinkConfig, SerialLinkConfig, SerialProtocol};
use serde::Serialize;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[path = "rfd_modem/driver.rs"]
mod driver;
#[path = "rfd_modem/link_stats.rs"]
mod link_stats;
#[path = "rfd_modem/plans_and_status.rs"]
mod plans_and_status;
#[path = "rfd_modem/run.rs"]
mod run;
pub(crate) use driver::*;
pub(crate) use link_stats::*;
pub(crate) use plans_and_status::*;
pub(crate) use run::*;

/// Byte transport to one modem. `read` returns `Ok(0)` after a short poll
/// interval with nothing received. `sleep` and `now` let tests use a virtual clock.
pub(crate) trait ModemIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize>;
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn now(&self) -> Duration;
    fn sleep(&mut self, duration: Duration);
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// Host silence before `+++` (manual p. 5: "at least one second").
    pub guard: Duration,
    /// Wait for `OK` after `+++`. SiK-derived firmware answers after its own
    /// one-second post-guard.
    pub plus_reply: Duration,
    pub command: Duration,
    /// Quiet gap that ends an answer without a trailing `OK` (ATI, ATI5, ATSn?).
    pub idle: Duration,
    pub save: Duration,
    /// Reboot time after `ATZ`. Undocumented; generous on purpose.
    pub reboot: Duration,
    /// Hard bound on one whole check, including a write and its verification.
    pub overall: Duration,
}

pub(crate) const TIMING: Timing = Timing {
    guard: Duration::from_millis(1100),
    plus_reply: Duration::from_millis(2500),
    command: Duration::from_millis(1000),
    idle: Duration::from_millis(150),
    save: Duration::from_millis(2000),
    reboot: Duration::from_millis(4000),
    overall: Duration::from_secs(40),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Skip,
    Verify,
    Fix,
    /// Operator "Reset radio": reboot the modem with ATZ. Never configurable
    /// as the startup mode (`Mode::parse` does not accept it).
    Reset,
}

impl Mode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "skip" | "off" => Some(Self::Skip),
            "verify" | "read" => Some(Self::Verify),
            "fix" | "on" => Some(Self::Fix),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Policy {
    /// Written when it differs.
    Fix,
    /// Must match the other nodes; differences are surfaced, never written.
    ReportOnly,
    /// Recorded for the operator; no expectation.
    Info,
}

#[derive(Clone, Debug)]
pub(crate) struct Expect {
    pub number: u8,
    pub names: &'static [&'static str],
    pub value: Option<i64>,
    pub policy: Policy,
}

#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub regs: Vec<Expect>,
}

/// Values the plan needs from the selected profile and the local link.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProfileValues {
    pub serial_baud: u64,
    pub air_bps: u64,
    pub max_data_bytes: u64,
    pub max_retries: u64,
    pub broadcast_retries: u64,
    pub serial_break_ms: u64,
    pub tx_encapsulation: u64,
    pub rx_encapsulation: u64,
    pub hardware_flow_control: bool,
    /// The operator marked this profile as set on GS, RRLS and RF. Only then
    /// may link-wide registers (manual Table 3-2 "must be the same") be written.
    pub rolled_out_all_nodes: bool,
}

const BROADCAST_DESTID: i64 = 32768;

#[cfg(test)]
#[path = "rfd_modem_tests.rs"]
mod tests;
