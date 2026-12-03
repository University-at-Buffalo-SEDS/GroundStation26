//! Reading the modem's own link statistics (`ATI7`) in a short command-mode
//! window, cancelled at once by an Abort. See `radio_link_stats.rs`.

use super::super::radio_link_stats::{
    self as stats, ModemSample, ReadOutcome, ReadTrigger, parse_ati7,
};
use super::*;

/// Timing for a statistics read: the check's, but bounded at 5 s (a normal
/// read takes about 3 s; no writes and no reboot unless `ATO` fails). A
/// silent modem gives up after one attempt and its probe.
pub(crate) const STATS_TIMING: Timing = Timing {
    overall: Duration::from_secs(5),
    ..TIMING
};

/// How long to wait for an `ERROR` after `ATO` (it prints nothing on success).
const ATO_WAIT: Duration = Duration::from_millis(150);

/// The result of one read, before the station adds its own counters.
pub(crate) struct StatsRead {
    pub outcome: ReadOutcome,
    pub summary: String,
    pub identity: Option<String>,
    pub raw: Vec<String>,
    pub data_mode: &'static str,
    pub duration_ms: u64,
}

impl Driver<'_> {
    /// Like `command`, but keeps whole lines (an ATI7 line is over 100
    /// characters) and stops at the first quiet gap after a line.
    fn command_lines(
        &mut self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<(bool, Vec<String>), Abort> {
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
            let text = String::from_utf8_lossy(&self.rx).to_string();
            let complete = text.rfind(['\r', '\n']).map_or("", |end| &text[..end]);
            let lines: Vec<String> = complete
                .split(['\r', '\n'])
                .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case(cmd))
                .map(|l| l.chars().take(400).collect())
                .take(16)
                .collect();
            let error = lines.iter().any(|l| l == "ERROR");
            let quiet = now.saturating_sub(last_data) >= self.t.idle;
            if error || (quiet && !lines.is_empty()) || now.saturating_sub(start) >= timeout {
                self.rx.clear();
                return Ok((error, lines.into_iter().filter(|l| l != "OK").collect()));
            }
            self.left()?;
        }
    }

    /// Back to data mode as fast as possible: `ATO` (silent on success),
    /// once more on `ERROR`, then `ATZ`. Never cancellable.
    fn leave_quickly(&mut self) -> &'static str {
        self.cancel = None;
        // A command mode entered after the deadline still has to be left.
        self.deadline = self.io.now() + Duration::from_secs(6);
        for _ in 0..2 {
            // A leading CR ends any partial line (or breaks a `+++` the
            // modem has not yet accepted: then these bytes are plain data).
            if self.write_all(b"\r").is_err() {
                return "unknown";
            }
            match self.command("ATO", ATO_WAIT) {
                Ok(answer) if !answer.error => return "resumed",
                Ok(_) => {}
                Err(_) => return "unknown",
            }
        }
        if self.reboot().is_ok() {
            "rebooted"
        } else {
            "unknown"
        }
    }
}

/// Enters command mode, reads `ATI` and `ATI7`, and leaves with `ATO`.
/// `cancel` is polled at every wait: before `+++` it ends the read with
/// nothing sent; after `+++` the modem is sent `ATO` at once.
pub(crate) fn read_stats(
    io: &mut dyn ModemIo,
    timing: Timing,
    cancel: &dyn Fn() -> bool,
) -> StatsRead {
    let started = io.now();
    let mut d = Driver {
        deadline: started + timing.overall,
        io,
        t: timing,
        rx: Vec::with_capacity(512),
        saw_plus_ok: false,
        plus_sent: false,
        cancel: Some(cancel),
    };
    let mut identity = None;
    let mut raw = Vec::new();
    let result = (|| -> Result<(ReadOutcome, String), Abort> {
        if !d.enter_command_mode()? {
            return Ok((
                ReadOutcome::NoResponse,
                "modem did not enter command mode; nothing read".into(),
            ));
        }
        identity = d.command("ATI", d.t.command)?.lines.first().cloned();
        let (error, lines) = d.command_lines("ATI7", d.t.command)?;
        raw = lines;
        if error || parse_ati7(&raw).is_none() {
            return Ok((
                ReadOutcome::Unparsed,
                "the modem's ATI7 answer holds no counters this station reads; the raw answer is kept".into(),
            ));
        }
        Ok((ReadOutcome::Read, "modem link statistics read".into()))
    })();
    let entered = d.plus_sent;
    let (outcome, summary) = match result {
        Ok(done) => done,
        Err(Abort::Cancelled) => (
            ReadOutcome::Cancelled,
            if entered {
                "cancelled (Abort or station state change); the radio was given back at once".into()
            } else {
                "cancelled before the modem was touched".into()
            },
        ),
        Err(Abort::Deadline) if !d.saw_plus_ok => (
            ReadOutcome::NoResponse,
            "modem did not enter command mode within the time bound; nothing read".into(),
        ),
        Err(Abort::Deadline) => (ReadOutcome::Failed, "read exceeded its time bound".into()),
        Err(Abort::Io(e)) => (ReadOutcome::Failed, format!("serial error: {e}")),
    };
    let data_mode = if entered {
        d.leave_quickly()
    } else {
        "untouched"
    };
    StatsRead {
        outcome,
        summary,
        identity,
        raw,
        data_mode,
        duration_ms: d.io.now().saturating_sub(started).as_millis() as u64,
    }
}

/// The AV-bay link is a raw-UART serial radio (an RFD) on a real port.
pub(crate) fn av_bay_is_raw_radio() -> bool {
    AV_BAY.get().and_then(raw_radio).is_some() && !simulated_link()
}

/// A modem check, reset or statistics read owns the radio.
pub(crate) fn busy() -> bool {
    RUNNING.load(Ordering::Acquire) || HOLD.load(Ordering::Acquire)
}

/// Starts a statistics read on its own thread: the radio worker releases
/// the port, the read runs, the port reopens. Refused unless the station
/// allows it now (`radio_link_stats::gate`, which is stricter than the
/// modem check's) and no Abort is pending.
pub(crate) fn request_link_stats_read(trigger: ReadTrigger) -> Result<(), String> {
    let link = AV_BAY
        .get()
        .ok_or_else(|| "the AV-bay link is not configured".to_string())?;
    let serial = raw_radio(link)
        .ok_or_else(|| "the AV-bay link is not a raw-UART RFD radio".to_string())?
        .clone();
    if simulated_link() {
        return Err("the AV-bay link is simulated".into());
    }
    stats::start_allowed()?;
    gate()?;
    if RUNNING.load(Ordering::Acquire) || HOLD.swap(true, Ordering::AcqRel) {
        return Err("a modem check or statistics read is already running".into());
    }
    let epoch = stats::abort_epoch();
    let releases = RELEASES.load(Ordering::Acquire);
    stats::note_hold();
    std::thread::Builder::new()
        .name("rfd-link-stats".into())
        .spawn(move || {
            let cancel =
                move || stats::abort_epoch() != epoch || stats::gate().is_err() || gate().is_err();
            let until = Instant::now() + Duration::from_secs(3);
            while RELEASES.load(Ordering::Acquire) == releases
                && Instant::now() < until
                && !cancel()
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            let read = if cancel() {
                StatsRead {
                    outcome: ReadOutcome::Cancelled,
                    summary: "cancelled before the modem was touched".into(),
                    identity: None,
                    raw: Vec::new(),
                    data_mode: "untouched",
                    duration_ms: 0,
                }
            } else if RELEASES.load(Ordering::Acquire) == releases {
                StatsRead {
                    outcome: ReadOutcome::Failed,
                    summary: "the radio link did not release the port; not read".into(),
                    identity: None,
                    raw: Vec::new(),
                    data_mode: "untouched",
                    duration_ms: 0,
                }
            } else {
                run_stats_on_port(&serial, &cancel)
            };
            HOLD.store(false, Ordering::Release);
            finish(trigger, read);
        })
        .map_err(|e| {
            HOLD.store(false, Ordering::Release);
            format!("could not start the statistics read: {e}")
        })?;
    Ok(())
}

fn run_stats_on_port(serial: &SerialLinkConfig, cancel: &dyn Fn() -> bool) -> StatsRead {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return StatsRead {
            outcome: ReadOutcome::Failed,
            summary: "a modem check is running".into(),
            identity: None,
            raw: Vec::new(),
            data_mode: "untouched",
            duration_ms: 0,
        };
    }
    let read = match open_port(serial) {
        Ok(mut io) => read_stats(&mut io, STATS_TIMING, cancel),
        Err(error) => StatsRead {
            outcome: ReadOutcome::Failed,
            summary: format!("could not open {}: {error}", serial.port),
            identity: None,
            raw: Vec::new(),
            data_mode: "untouched",
            duration_ms: 0,
        },
    };
    RUNNING.store(false, Ordering::Release);
    read
}

pub(crate) fn finish(trigger: ReadTrigger, read: StatsRead) -> ModemSample {
    let counters = if read.outcome == ReadOutcome::Read {
        parse_ati7(&read.raw)
    } else {
        None
    };
    let sample = stats::record_modem(ModemSample {
        unix_ms: unix_ms(),
        trigger,
        outcome: read.outcome,
        summary: read.summary,
        identity: read.identity,
        counters,
        signal: None,
        modem_interval: None,
        host_interval: None,
        damaged_vs_lost: None,
        raw: read.raw,
        radio_hold_ms: read.duration_ms,
        data_mode: read.data_mode,
        host_totals: None,
    });
    let line = format!(
        "RFD link statistics ({:?}): {:?}: {} (radio held {} ms, data mode {})",
        sample.trigger, sample.outcome, sample.summary, sample.radio_hold_ms, sample.data_mode
    );
    if matches!(sample.outcome, ReadOutcome::Read | ReadOutcome::Cancelled) {
        log::info!("{line}");
    } else {
        log::warn!("{line}");
    }
    sample
}
