//! Modem plans, AT answers, the `Driver` and register snapshots.

use super::*;

impl Plan {
    pub(crate) fn new(p: ProfileValues) -> Self {
        let n = |v: u64| i64::try_from(v).ok();
        let fix = |number, names, value| Expect {
            number,
            names,
            value,
            policy: Policy::Fix,
        };
        let report = |number, names, value| Expect {
            number,
            names,
            value,
            policy: Policy::ReportOnly,
        };
        let info = |number, names| Expect {
            number,
            names,
            value: None,
            policy: Policy::Info,
        };
        // Must match on every node (Table 3-2). Writing one node alone would
        // create the mismatch the manual forbids, so these are written only
        // for a profile marked as rolled out to all nodes.
        let link = |number, names, value| Expect {
            number,
            names,
            value,
            policy: if p.rolled_out_all_nodes {
                Policy::Fix
            } else {
                Policy::ReportOnly
            },
        };
        Self {
            regs: vec![
                // Changing S1 would cut this host off; if we can talk, it matches.
                // S2 and S17 are link-critical and never written by one node.
                report(1, &["SERIAL_SPEED"], n(p.serial_baud / 1000)),
                report(2, &["AIR_SPEED"], n(p.air_bps / 1000)),
                link(3, &["MAX_DATA"], n(p.max_data_bytes)),
                link(4, &["MAX_RETRIES"], n(p.max_retries)),
                link(5, &["GLOBAL_RETRIES"], n(p.broadcast_retries)),
                fix(
                    6,
                    &[
                        "SER_BREAK_DETECT_MS",
                        "SER_BREAK_DETECT",
                        "SERIAL_BREAK",
                        "SER_BRK_DETMS",
                    ],
                    n(p.serial_break_ms),
                ),
                link(
                    7,
                    &["TXENCAP", "TX_ENCAP", "TX_ENCAP_METHOD"],
                    n(p.tx_encapsulation),
                ),
                link(
                    8,
                    &["RXENCAP", "RX_ENCAP", "RX_ENCAP_METHOD"],
                    n(p.rx_encapsulation),
                ),
                info(9, &["NETID", "NET_ID"]),
                info(10, &["NODEID", "NODE_ID"]),
                fix(11, &["DESTID", "DEST_ID"], Some(BROADCAST_DESTID)),
                info(12, &["TXPOWER", "TX_POWER"]),
                fix(13, &["MAVLINK1", "MAVLINK"], Some(0)),
                info(14, &["MIN_FREQ"]),
                info(15, &["MAX_FREQ"]),
                info(16, &["NUM_CHANNELS"]),
                // Registers are matched by the name the modem reports (ATI5); the
                // number is only the documented fallback. ASYNC 4.03 on RFD900x2
                // inserts DUTY_CYCLE at S17, shifting LBT_RSSI to S18 and RTSCTS to S19.
                // "This parameter shouldn't be changed" and must match (Table 3-2).
                report(17, &["LBT_RSSI"], Some(0)),
                info(17, &["DUTY_CYCLE"]),
                // Local. Must agree with the host's flow control, or the
                // modem can hold its serial output on an unwired CTS line.
                fix(18, &["RTSCTS"], Some(i64::from(p.hardware_flow_control))),
                info(19, &["ENCRYPTION_LEVEL", "ENCRYPTION"]),
                info(22, &["ANTMODE", "ANT_MODE", "RESV"]),
            ],
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Skipped,
    Matched,
    Applied,
    /// Differences remain: verify-only mode, report-only registers, or writes blocked.
    Mismatch,
    ApplyFailed,
    VerifyFailed,
    NoResponse,
    Failed,
    /// Operator reset: the modem accepted command mode and was rebooted.
    Reset,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Trigger {
    Startup,
    Operator,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DataMode {
    /// Command mode was never entered.
    Untouched,
    /// `ATO` accepted.
    Resumed,
    /// Restored by `ATZ`.
    Rebooted,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MapSource {
    Ati5Names,
    Fingerprint,
    Unconfirmed,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct RegisterRow {
    pub number: u8,
    pub name: Option<String>,
    pub observed: Option<i64>,
    pub expected: Option<i64>,
    pub policy: Policy,
    /// match, differs, unread, info or name_mismatch
    pub status: &'static str,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct WriteRow {
    pub number: u8,
    pub from: Option<i64>,
    pub to: i64,
    pub accepted: bool,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Report {
    pub outcome: Outcome,
    pub summary: String,
    pub trigger: Trigger,
    pub mode: Mode,
    pub identity: Option<String>,
    pub map_source: MapSource,
    pub registers: Vec<RegisterRow>,
    pub writes: Vec<WriteRow>,
    pub eeprom_saved: bool,
    /// AT&W was sent, acknowledged or not. Counts against the save budget.
    pub save_attempted: bool,
    pub rebooted: bool,
    pub data_mode: DataMode,
    pub forwarding: Option<String>,
    pub warnings: Vec<String>,
    pub finished_unix_ms: u64,
    pub duration_ms: u64,
}
impl Report {
    pub(super) fn new(trigger: Trigger, mode: Mode) -> Self {
        Self {
            outcome: Outcome::Failed,
            summary: String::new(),
            trigger,
            mode,
            identity: None,
            map_source: MapSource::Unconfirmed,
            registers: Vec::new(),
            writes: Vec::new(),
            eeprom_saved: false,
            save_attempted: false,
            rebooted: false,
            data_mode: DataMode::Untouched,
            forwarding: None,
            warnings: Vec::new(),
            finished_unix_ms: 0,
            duration_ms: 0,
        }
    }
    pub(crate) fn skipped(trigger: Trigger, mode: Mode, reason: impl Into<String>) -> Self {
        let mut report = Self::new(trigger, mode);
        report.outcome = Outcome::Skipped;
        report.summary = reason.into();
        report.finished_unix_ms = unix_ms();
        report
    }
    pub(crate) fn failed(trigger: Trigger, mode: Mode, reason: impl Into<String>) -> Self {
        let mut report = Self::skipped(trigger, mode, reason);
        report.outcome = Outcome::Failed;
        report
    }
    /// Anything other than a clean match or a successful fix needs the operator.
    pub(crate) fn needs_attention(&self) -> bool {
        !matches!(
            self.outcome,
            Outcome::Matched | Outcome::Applied | Outcome::Reset
        ) || !self.warnings.is_empty()
    }
}
pub(super) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
pub(super) struct Driver<'a> {
    pub(super) io: &'a mut dyn ModemIo,
    pub(super) t: Timing,
    pub(super) deadline: Duration,
    pub(super) rx: Vec<u8>,
    pub(super) saw_plus_ok: bool,
    /// Set once `+++` reached the modem: it may enter command mode.
    pub(super) plus_sent: bool,
    /// Polled at every wait; true ends the run with `Abort::Cancelled` (the
    /// link-statistics read gives the radio back at once for an Abort).
    pub(super) cancel: Option<&'a dyn Fn() -> bool>,
}
#[derive(Debug, Default)]
pub(super) struct Answer {
    pub(super) lines: Vec<String>,
    pub(super) ok: bool,
    pub(super) error: bool,
}
pub(super) enum Abort {
    Io(io::Error),
    Deadline,
    Cancelled,
}
impl From<io::Error> for Abort {
    fn from(error: io::Error) -> Self {
        Abort::Io(error)
    }
}
pub(super) const RX_LIMIT: usize = 16 * 1024;
impl Driver<'_> {
    pub(super) fn left(&self) -> Result<Duration, Abort> {
        if self.cancel.is_some_and(|cancel| cancel()) {
            return Err(Abort::Cancelled);
        }
        let now = self.io.now();
        if now >= self.deadline {
            return Err(Abort::Deadline);
        }
        Ok(self.deadline - now)
    }
    pub(super) fn sleep(&mut self, duration: Duration) -> Result<(), Abort> {
        let duration = duration.min(self.left()?);
        if self.cancel.is_none() {
            self.io.sleep(duration);
            return Ok(());
        }
        // Cancellable: wake every 20 ms to poll the cancel condition.
        let until = self.io.now() + duration;
        loop {
            let now = self.io.now();
            if now >= until {
                return Ok(());
            }
            self.io.sleep((until - now).min(Duration::from_millis(20)));
            self.left()?;
        }
    }
    /// Retries partial writes; a write that makes no progress is an error.
    pub(super) fn write_all(&mut self, mut bytes: &[u8]) -> Result<(), Abort> {
        let mut stalls = 0;
        while !bytes.is_empty() {
            self.left()?;
            match self.io.write(bytes) {
                Ok(0) => {
                    stalls += 1;
                    if stalls > 50 {
                        return Err(Abort::Io(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "modem accepted no bytes",
                        )));
                    }
                    self.io.sleep(Duration::from_millis(10));
                }
                Ok(n) => {
                    stalls = 0;
                    bytes = &bytes[n.min(bytes.len())..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.io.sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    /// Reads whatever arrives within `window`, bounded in size.
    pub(super) fn pump(&mut self) -> Result<usize, Abort> {
        let mut buf = [0u8; 256];
        let n = match self.io.read(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                0
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => 0,
            Err(e) => return Err(e.into()),
        };
        self.rx.extend_from_slice(&buf[..n]);
        if self.rx.len() > RX_LIMIT {
            let excess = self.rx.len() - RX_LIMIT;
            self.rx.drain(..excess);
        }
        Ok(n)
    }
    /// Discards pending input. Air data may stream continuously, so the
    /// drain is time-bounded rather than waiting for silence.
    pub(super) fn drain(&mut self, window: Duration) -> Result<(), Abort> {
        let start = self.io.now();
        let mut last_byte = start;
        loop {
            self.left()?;
            if self.pump()? > 0 {
                last_byte = self.io.now();
            }
            let now = self.io.now();
            if now.saturating_sub(start) >= window
                || now.saturating_sub(last_byte) >= Duration::from_millis(100)
            {
                break;
            }
        }
        self.rx.clear();
        Ok(())
    }
    /// Waits for the `+++` answer. Air data may itself contain "OK", so an
    /// OK counts only once a guard time has passed since `+++` and the line
    /// has then gone quiet: in command mode the modem stops passing air data.
    pub(super) fn wait_for_plus_ok(&mut self) -> Result<bool, Abort> {
        let start = self.io.now();
        let settle = self.t.guard + Duration::from_millis(100);
        let quiet = Duration::from_millis(200);
        let mut seen = false;
        let mut last_byte = start;
        loop {
            self.left()?;
            if self.pump()? > 0 {
                last_byte = self.io.now();
            }
            if contains_ok_line(&self.rx) {
                seen = true;
                self.rx.clear();
            }
            let now = self.io.now();
            if seen && now.saturating_sub(start) >= settle && now.saturating_sub(last_byte) >= quiet
            {
                self.rx.clear();
                return Ok(true);
            }
            if now.saturating_sub(start) >= self.t.plus_reply {
                self.rx.clear();
                return Ok(false);
            }
        }
    }
    /// Sends one AT command and collects its answer. An answer ends on an
    /// `OK`/`ERROR` line, on a quiet gap after at least one line, or on timeout.
    pub(super) fn command(&mut self, cmd: &str, timeout: Duration) -> Result<Answer, Abort> {
        self.rx.clear();
        self.write_all(cmd.as_bytes())?;
        self.write_all(b"\r")?;
        let start = self.io.now();
        let mut last_data = start;
        loop {
            let n = self.pump()?;
            let now = self.io.now();
            if n > 0 {
                last_data = now;
            }
            let answer = parse_answer(&self.rx, cmd);
            if answer.ok || answer.error {
                self.rx.clear();
                return Ok(answer);
            }
            let quiet = now.saturating_sub(last_data) >= self.t.idle;
            if (quiet && !answer.lines.is_empty()) || now.saturating_sub(start) >= timeout {
                self.rx.clear();
                return Ok(answer);
            }
            self.left()?;
        }
    }
    pub(super) fn enter_command_mode(&mut self) -> Result<bool, Abort> {
        for attempt in 0..2 {
            self.sleep(self.t.guard)?;
            self.drain(Duration::from_millis(200))?;
            // Release notes 2.69: three '+' in quick succession are accepted.
            self.write_all(b"+++")?;
            self.plus_sent = true;
            if self.wait_for_plus_ok()? {
                self.saw_plus_ok = true;
                // Confirm: air data can contain "OK". In command mode the
                // modem no longer passes air data, so this answer is clean.
                if self.command("AT", self.t.command)?.ok {
                    return Ok(true);
                }
            }
            if attempt == 0 {
                // The modem may already be in command mode (for example
                // after an interrupted check), where "+++" is just text.
                self.write_all(b"\r")?;
                self.drain(Duration::from_millis(200))?;
                if self.command("AT", self.t.command)?.ok {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    pub(super) fn read_value(&mut self, number: u8) -> Result<Option<i64>, Abort> {
        let answer = self.command(&format!("ATS{number}?"), self.t.command)?;
        if answer.error {
            return Ok(None);
        }
        Ok(answer.lines.iter().find_map(|l| parse_int(l)))
    }
    /// `ATO` usually prints nothing; only an explicit `ERROR` means it failed.
    /// The fallback is `ATZ`, which boots the modem into data mode.
    pub(super) fn exit_command_mode(&mut self, report: &mut Report) {
        for _ in 0..2 {
            match self.command("ATO", Duration::from_millis(300)) {
                Ok(answer) if !answer.error => {
                    report.data_mode = DataMode::Resumed;
                    return;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        report
            .warnings
            .push("modem did not accept ATO; rebooting it into data mode".into());
        if self.reboot().is_ok() {
            report.data_mode = DataMode::Rebooted;
            report.rebooted = true;
        } else {
            report.data_mode = DataMode::Unknown;
            report
                .warnings
                .push("modem may still be in command mode; power-cycle it".into());
        }
    }
    pub(super) fn reboot(&mut self) -> Result<(), Abort> {
        self.write_all(b"ATZ\r")?;
        // ATZ does not answer; the modem restarts in data mode.
        self.io.sleep(self.t.reboot);
        self.rx.clear();
        Ok(())
    }
}
pub(super) fn contains_ok_line(rx: &[u8]) -> bool {
    rx.windows(4).any(|w| w == b"OK\r\n")
        || rx.windows(3).any(|w| w == b"OK\r")
        || rx.ends_with(b"OK\n")
}
pub(super) fn parse_answer(rx: &[u8], cmd: &str) -> Answer {
    let mut answer = Answer::default();
    let text = String::from_utf8_lossy(rx);
    // Only complete lines count; a partial trailing line may still grow.
    let complete = match text.rfind(['\r', '\n']) {
        Some(end) => &text[..end],
        None => "",
    };
    for raw in complete.split(['\r', '\n']) {
        let line: String = raw.chars().filter(|c| !c.is_control()).collect();
        let line = line.trim();
        if line.is_empty() || line.eq_ignore_ascii_case(cmd) {
            continue;
        }
        if line == "OK" {
            answer.ok = true;
        } else if line == "ERROR" {
            answer.error = true;
        } else if answer.lines.len() < 64 {
            answer.lines.push(line.chars().take(120).collect());
        }
    }
    answer
}
pub(super) fn parse_int(line: &str) -> Option<i64> {
    let line = line.trim();
    (!line.is_empty() && line.len() <= 12)
        .then(|| line.parse::<i64>().ok())
        .flatten()
}
/// One `ATI5` line: `S5:GLOBAL_RETRIES=10`.
pub(super) fn parse_ati5_line(line: &str) -> Option<(u8, String, i64)> {
    let rest = line.trim().strip_prefix('S')?;
    let (number, rest) = rest.split_once(':')?;
    let (name, value) = rest.split_once('=')?;
    let number = number.trim().parse::<u8>().ok()?;
    let name = name.trim();
    if name.is_empty()
        || name.len() > 32
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '-'))
    {
        return None;
    }
    Some((number, name.to_ascii_uppercase(), parse_int(value)?))
}
pub(super) fn names_match(observed: &str, expected: &[&str]) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_uppercase()
    };
    let observed = norm(observed);
    expected.iter().any(|e| norm(e) == observed)
}
pub(super) struct Snapshot {
    pub(super) named: Vec<(u8, String, i64)>,
    pub(super) values: Vec<(u8, Option<String>, Option<i64>)>,
}
pub(super) fn read_snapshot(d: &mut Driver<'_>, plan: &Plan) -> Result<Snapshot, Abort> {
    let ati5 = d.command("ATI5", d.t.command * 2)?;
    let named: Vec<_> = ati5
        .lines
        .iter()
        .filter_map(|l| parse_ati5_line(l))
        .collect();
    let mut values = Vec::new();
    for expect in &plan.regs {
        if let Some((_, name, value)) = named.iter().find(|(n, _, _)| *n == expect.number) {
            values.push((expect.number, Some(name.clone()), Some(*value)));
        } else {
            let value = d.read_value(expect.number)?;
            values.push((expect.number, None, value));
        }
    }
    Ok(Snapshot { named, values })
}
/// Whether a register's number is trusted for a write.
pub(super) fn map_source(identity: Option<&str>, snap: &Snapshot, plan: &Plan) -> MapSource {
    let fixed = plan.regs.iter().filter(|e| e.policy == Policy::Fix);
    // Every writable register must be found by its own name somewhere in ATI5.
    let all_named = fixed.clone().all(|e| {
        snap.named
            .iter()
            .any(|(_, name, _)| names_match(name, e.names))
    });
    if all_named {
        return MapSource::Ati5Names;
    }
    if !snap.named.is_empty() {
        // Names exist but differ from V1.1: a different map. Never guess.
        return MapSource::Unconfirmed;
    }
    let value = |number: u8| {
        snap.values
            .iter()
            .find(|(n, _, _)| *n == number)
            .and_then(|(_, _, v)| *v)
    };
    let expected = |number: u8| {
        plan.regs
            .iter()
            .find(|e| e.number == number)
            .and_then(|e| e.value)
    };
    // The V1.1 manual's numbering (Table 3-2) is the asynchronous 2.x
    // firmware's. RFD ASYNC 4.03 on RFD900x2 numbers differently above S5
    // (S17 DUTY_CYCLE, S18 LBT_RSSI, S19 RTSCTS), so a 4.x modem that lists no
    // names is never fingerprinted: a V1.1-numbered RTSCTS write would land on
    // its LBT_RSSI.
    let async_identity = identity.is_some_and(|s| {
        let s = s.to_ascii_uppercase();
        s.contains("ASYNC") && !s.split_whitespace().any(|word| word.starts_with("4."))
    });
    let fingerprint = async_identity
        && value(1).is_some()
        && value(1) == expected(1)
        && value(3).is_some_and(|v| (1..=4068).contains(&v))
        && value(2)
            .is_some_and(|v| [12, 56, 64, 100, 125, 188, 200, 224, 250, 500, 830].contains(&v))
        && value(11).is_some_and(|v| (1..=65535).contains(&v));
    if fingerprint {
        MapSource::Fingerprint
    } else {
        MapSource::Unconfirmed
    }
}
