//! The fixed fill mass limit (Rylan, msg182 and msg217, 2026-12-09/10; the
//! close of a hand-opened Nitrous again msg439, 2026-12-24).
//!
//! At 8.9 kg on the 50 kg cell the station closes Nitrous (a fill stops, a
//! Nitrous opened by hand is closed) and LOCKS it: every open is refused, from
//! the app, the panel, the RRLS and the sequences, until the mass has really
//! dropped. Only Nitrous: closes, Dump, Vent, Cancel, ABORT, Nitrogen and the
//! overpressure protection are not affected.
//!
//! The mass is always the 50 kg cell's own reading, whatever the fill source
//! (the 1000 kg cell is never the fill mass here). Nothing unlocks by itself:
//! when every reading stays below [`RELEASE_BELOW_KG`] for [`RELEASE_HOLD_MS`]
//! without a gap longer than [`RELEASE_GAP_MS`], an operator may allow
//! Nitrous again (Rylan, msg559), only while the cell is still watched. A
//! missing, frozen or faulty reading never releases: locked stays locked. A
//! fill does not start, or resume, while the limit cannot be watched, and a
//! running fill pauses when it can no longer be watched, unless the ignore
//! switch is on.
//!
//! A locked tank stays locked through a station restart (a small file beside
//! the qualification record). The separate "Ignore fill mass limit" switch,
//! for load cells that act up, removes only this lock and stop. It opens no
//! valve, is recorded with the operator, the time and the reading, and ends
//! by itself with Cancel fill, ABORT, the end of the fill, a change of the fill
//! source or a station restart (it is never saved), or when switched off.
use super::*;
use serde::Serialize;
use std::path::PathBuf;

/// The fixed fill mass limit, kg on the 50 kg cell.
pub(crate) const FILL_MASS_LIMIT_KG: f32 = 8.9;

/// Vent rule for `filled` (coordinator review): a vent shows the tank empty
/// only if the tank PT read at least this much since `filled` was set. The
/// Valve Board's tank PT floats near 0 psi when unplugged, so a PT that never
/// read high proves nothing; the operator's reset stays the explicit route.
pub(crate) const VENT_HIGH_PSI: f32 = 100.0;
/// ... then every fresh tank PT sample stayed at or below
/// `overpressure::TRUST_ZERO_PSI` for this long, with Vent reported open
/// the whole time ...
pub(crate) const VENT_LOW_HOLD_MS: u64 = 60_000;
/// ... and no two samples further apart than this.
pub(crate) const VENT_SAMPLE_GAP_MS: u64 = 1_000;
/// ... and the 50 kg cell watched and reading within this of zero (on its
/// kept pre-fill zero; a broken or open-bridge cell reads well below zero) for the same minute: an unplugged PT reads about 0 and is
/// not told from an empty tank by the PT alone.
pub(crate) const VENT_CELL_EMPTY_KG: f32 = 0.5;
/// A tank PT sample at or below `overpressure::TRUST_ZERO_PSI` within this
/// long after one at or above [`VENT_HIGH_PSI`] is not a vent (no vent
/// empties the tank that fast; a PT that drops out does): the low run starts
/// again and a fresh high reading is needed. Conservative, without real vent
/// data to set it from: a slower drop-out is caught by the cell condition.
pub(crate) const VENT_DECAY_MIN_MS: u64 = 5_000;
/// Every reading below this ...
pub(crate) const RELEASE_BELOW_KG: f32 = 8.7;
/// Valid readings at or above the limit in a row that lock (Rylan, msg559:
/// one sample must not trip it). The 50 kg cell reports at 20 Hz with
/// 0.01-0.08 kg of noise and single spikes and steps of up to 0.36 kg
/// (docs/loadcell-investigation-2026-11.md), so one sample above the limit
/// is not a crossing; three in a row (100 ms more than one) is. At the
/// fastest fill rate the station models (0.47 kg/s: 8.5 kg in 18 s) the
/// wait adds at most 2 x 50 ms x 0.47 kg/s = 0.05 kg before the lock.
pub(crate) const TRIP_COUNT: u32 = 3;
/// A 50 kg cell reading outside this range (kg) is a railed or out-of-range
/// value, not a reading: it counts neither toward nor against the trip; it
/// withdraws a release (the release time starts again).
pub(crate) const VALID_MIN_KG: f32 = -5.0;
pub(crate) const VALID_MAX_KG: f32 = 60.0;
/// ... for this long releases the lock.
pub(crate) const RELEASE_HOLD_MS: u64 = 3_000;
/// A longer gap between two readings starts the release time again.
pub(crate) const RELEASE_GAP_MS: u64 = 1_000;
/// A reading older than this is no reading.
pub(crate) const FRESH_MS: u64 = 2_000;
/// The same exact value for this long and at least [`FROZEN_COUNT`] readings
/// is frozen: it is not watched and never releases the lock.
pub(crate) const FROZEN_MS: u64 = 3_000;
pub(crate) const FROZEN_COUNT: u32 = 10;
/// The readings the zero warning looks at (`fill_zero`).
pub(crate) const WINDOW_MS: u64 = 3_000;

pub(crate) const LOCKED_REASON: &str =
    "Tank is at 8.9 kg or more: Nitrous is locked until the mass drops";
pub(crate) const IGNORED_NOTICE: &str = "Fill mass limit ignored";
pub(crate) const REOPEN_LABEL: &str = "Allow Nitrous again";
pub(crate) const REOPEN_UNAVAILABLE: &str =
    "Nitrous can be allowed again once the 50 kg cell reads below 8.7 kg for 3 s.";
pub(crate) const REOPEN_NOT_WATCHED: &str =
    "Nitrous can be allowed again only while the 50 kg cell has a live, moving reading.";
pub(crate) const REOPEN_RRLS: &str = "Allow Nitrous again on the main station.";
/// Start fill and Resume refused while the limit cannot be watched (review
/// H1): the ignore switch is the way to fill without it.
pub(crate) const START_NOT_WATCHED: &str = "The 8.9 kg fill mass limit cannot be watched (the 50 kg cell has no live reading); switch on Ignore fill mass limit to fill without it";
pub(crate) const START_FROZEN: &str = "The 8.9 kg fill mass limit cannot be watched (the 50 kg cell reading is frozen); switch on Ignore fill mass limit to fill without it";
/// On an RRLS (its switch is the main station's): the same, without the hint.
pub(crate) const START_NOT_WATCHED_RRLS: &str =
    "The 8.9 kg fill mass limit cannot be watched (the 50 kg cell has no live reading)";
pub(crate) const START_FROZEN_RRLS: &str =
    "The 8.9 kg fill mass limit cannot be watched (the 50 kg cell reading is frozen)";
pub(crate) const READY_REASON: &str = "Tank was at 8.9 kg or more: the mass is now below 8.7 kg; press Allow Nitrous again to unlock Nitrous";
pub(crate) const SWITCH_LABEL: &str = "Ignore fill mass limit";
pub(crate) const SWITCH_OFF_LABEL: &str = "Use the fill mass limit again";
pub(crate) const NOT_WATCHED: &str =
    "The fill mass limit cannot be watched: the 50 kg cell has no live reading";
pub(crate) const FROZEN_NOTE: &str =
    "The fill mass limit cannot be watched: the 50 kg cell reading is frozen";

/// Who switched the limit off, when, and what the cell read then.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Ignore {
    pub by: Option<String>,
    pub at_ms: u64,
    pub reading_kg: Option<f32>,
    /// Switched on only because the cell could not be watched (no lock, no
    /// fill session): it ends by itself once the cell is watched again,
    /// unless a fill starts first (then it is that fill's switch).
    #[serde(skip)]
    pub until_watched: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Change {
    #[default]
    None,
    Locked,
    /// Below the release level long enough: Nitrous may be allowed again by
    /// an operator (it is not re-opened, nor allowed, by itself).
    ReleaseReady,
}

#[derive(Clone, Debug, Default)]
pub struct MassLock {
    locked: bool,
    below_since: Option<u64>,
    last: Option<Sample>,
    same_since: Option<u64>,
    same_count: u32,
    window: std::collections::VecDeque<Sample>,
    ignore: Option<Ignore>,
    close: CloseTrack,
    /// The fill ran (FillSetup or Filling) at the last tick.
    filling: bool,
    /// Valid readings at or above the limit in a row.
    above: u32,
    /// The release condition holds: an operator may allow Nitrous again.
    release_ready: bool,
    /// Nitrous was open or a fill ran since the tank was last shown empty:
    /// a completed vent (see [`VENT_HIGH_PSI`]), a nitrogen test the engine
    /// passed itself on a low baseline, or the operator's reset of the
    /// operation checks. Kept through a restart.
    filled: bool,
    /// Since `filled` was set, the tank PT read at least [`VENT_HIGH_PSI`]
    /// (a PT that is plugged in and was under pressure).
    pt_read_high: bool,
    /// Since when Vent has been reported open without a break, while
    /// `filled` and no fill or Nitrous open.
    vent_open_since: Option<u64>,
    /// The tank PT's current run of fresh samples at or below
    /// `overpressure::TRUST_ZERO_PSI`: (first sample, last sample) times.
    /// A higher, missing or invalid sample, or a gap over
    /// [`VENT_SAMPLE_GAP_MS`], ends the run.
    pt_low_run: Option<(u64, u64)>,
    /// When the tank PT last read at least [`VENT_HIGH_PSI`].
    pt_high_at: Option<u64>,
    /// Since when the 50 kg cell has read within [`VENT_CELL_EMPTY_KG`] of zero
    /// without a break (a live, moving reading with no gap over 1 s).
    cell_empty_since: Option<u64>,
    /// The engine's own nitrogen-test pass count at the last tick (None
    /// before the first tick). A restored `nitrogen_passed` is not a pass.
    nitrogen_passes: Option<u64>,
    /// Where a lock is kept through a restart; None keeps nothing (tests).
    path: Option<PathBuf>,
    /// Test only: fixtures that are not about this limit count the cell as
    /// watched.
    #[cfg(test)]
    assume_watched: bool,
    pub(crate) persist_error: Option<String>,
}

/// The station's own Nitrous close for this lock: one close, and at most one
/// more, only when SEDSnet gave up on actuator commands or the Actuator Board
/// was away since the first (review M2). A delivered close is the end: a
/// valve that still reads open is the operator's to check.
#[derive(Clone, Debug, Default)]
struct CloseTrack {
    /// When the first close went out (the lock's own fill pause or an
    /// automatic close).
    sent_at: Option<u64>,
    /// SEDSnet's count of actuator commands it gave up, at the last send.
    gave_up_at_send: u64,
    /// The Nitrous report went stale (the board was away) since the last send.
    away_since_send: bool,
    /// The one further close went out.
    retried: bool,
}

/// What the station sees of the actuator command delivery when it decides on
/// a close.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Delivery {
    /// SEDSnet holds no actuator command.
    pub(crate) idle: bool,
    /// A Nitrous close (an operator's, a Cancel's) is waiting for the report.
    pub(crate) close_pending: bool,
    /// SEDSnet's count of actuator commands it gave up so far.
    pub(crate) gave_up: u64,
}

#[derive(serde::Deserialize, Serialize)]
struct Saved {
    locked: bool,
    /// Nitrous was open or a fill ran since the tank was last shown empty
    /// (see `MassLock::filled`).
    #[serde(default)]
    filled: bool,
}

impl MassLock {
    pub(crate) fn locked(&self) -> bool {
        self.locked
    }
    pub(crate) fn ignored(&self) -> Option<&Ignore> {
        self.ignore.as_ref()
    }
    /// Whether a Nitrous open is refused now.
    pub(crate) fn refuses_open(&self) -> bool {
        self.locked && self.ignore.is_none()
    }
    /// The 50 kg cell's reading, if it is fresh.
    pub(crate) fn reading(&self, now: u64) -> Option<f32> {
        self.last
            .filter(|s| s.at_ms <= now && now - s.at_ms <= FRESH_MS)
            .map(|s| s.value)
    }
    pub(crate) fn frozen(&self, now: u64) -> bool {
        self.reading(now).is_some()
            && self.same_count >= FROZEN_COUNT
            && self
                .same_since
                .is_some_and(|since| now.saturating_sub(since) >= FROZEN_MS)
    }
    /// Live and not frozen.
    pub(crate) fn watched(&self, now: u64) -> bool {
        #[cfg(test)]
        if self.assume_watched {
            return true;
        }
        self.reading(now).is_some() && !self.frozen(now)
    }
    #[cfg(test)]
    pub(crate) fn assume_watched_for_test(&mut self) {
        self.assume_watched = true;
    }
    /// The fresh readings of the last [`WINDOW_MS`].
    pub(crate) fn window(&self, now: u64) -> impl Iterator<Item = f32> + '_ {
        self.window
            .iter()
            .filter(move |s| s.at_ms <= now && now - s.at_ms <= WINDOW_MS)
            .map(|s| s.value)
    }

    /// A 50 kg cell reading (None: missing or uncalibrated). A railed,
    /// non-finite or out-of-range value ([`VALID_MIN_KG`], [`VALID_MAX_KG`])
    /// is ignored: it changes nothing, so a cell that only sends such values
    /// goes stale and the limit reports that it cannot be watched.
    pub(crate) fn observe(&mut self, now: u64, value: Option<f32>) -> Change {
        let Some(value) = value else {
            self.cell_empty_since = None;
            self.last = None;
            self.below_since = None;
            self.release_ready = false;
            self.same_since = None;
            self.same_count = 0;
            self.window.clear();
            return Change::None;
        };
        if !value.is_finite() || !(VALID_MIN_KG..=VALID_MAX_KG).contains(&value) {
            // Not a reading: no count either way, but no release either.
            self.cell_empty_since = None;
            self.below_since = None;
            self.release_ready = false;
            return Change::None;
        }
        let gap = self
            .last
            .is_none_or(|last| now.saturating_sub(last.at_ms) > RELEASE_GAP_MS);
        if self.last.is_some_and(|last| last.value == value) && !gap {
            self.same_count = self.same_count.saturating_add(1);
        } else {
            self.same_since = Some(now);
            self.same_count = 1;
        }
        self.last = Some(Sample { value, at_ms: now });
        self.window.push_back(Sample { value, at_ms: now });
        while self
            .window
            .front()
            .is_some_and(|s| now.saturating_sub(s.at_ms) > WINDOW_MS)
        {
            self.window.pop_front();
        }
        // A frozen value counts neither toward nor against the trip.
        let frozen = self.frozen(now);
        // The vent rule's empty cell: near empty without a break.
        // (a gap over 1 s starts it again).
        self.cell_empty_since = if frozen || value.abs() > VENT_CELL_EMPTY_KG {
            None
        } else if gap {
            Some(now)
        } else {
            self.cell_empty_since.or(Some(now))
        };
        if !frozen {
            if value >= FILL_MASS_LIMIT_KG {
                self.above = self.above.saturating_add(1);
            } else {
                self.above = 0;
            }
        }
        if value >= FILL_MASS_LIMIT_KG {
            self.below_since = None;
            self.release_ready = false;
            if !self.locked && self.above >= TRIP_COUNT {
                self.locked = true;
                self.close = CloseTrack::default();
                self.persist();
                return Change::Locked;
            }
            return Change::None;
        }
        if !self.locked {
            return Change::None;
        }
        if value >= RELEASE_BELOW_KG || frozen {
            self.below_since = None;
            self.release_ready = false;
            return Change::None;
        }
        let since = match self.below_since {
            Some(since) if !gap => since,
            _ => now,
        };
        self.below_since = Some(since);
        if now.saturating_sub(since) >= RELEASE_HOLD_MS && !self.release_ready {
            self.release_ready = true;
            return Change::ReleaseReady;
        }
        Change::None
    }

    /// Nitrous was open or a fill ran since the last empty-tank checkout.
    pub(crate) fn filled(&self) -> bool {
        self.filled
    }
    pub(crate) fn set_filled(&mut self, filled: bool) {
        if self.filled != filled {
            self.filled = filled;
            self.pt_read_high = false;
            self.pt_high_at = None;
            self.vent_open_since = None;
            self.pt_low_run = None;
            self.persist();
        }
    }
    /// Every tank PT sample (fresh from its source, or None when missing or
    /// invalid): the vent rule's high reading and run of low samples.
    pub(crate) fn observe_tank_pressure(&mut self, sample: Option<Sample>) {
        let Some(sample) = sample.filter(|p| p.value.is_finite()) else {
            self.pt_low_run = None;
            return;
        };
        if sample.value >= VENT_HIGH_PSI {
            self.pt_high_at = Some(sample.at_ms);
            if self.filled {
                self.pt_read_high = true;
            }
        }
        if sample.value > overpressure::TRUST_ZERO_PSI {
            self.pt_low_run = None;
            return;
        }
        // A fall from high to low faster than a vent can empty the tank is a
        // PT that dropped out (an unplugged PT reads about 0): it proves
        // nothing, and a fresh high reading is needed again.
        if self
            .pt_high_at
            .is_some_and(|high| sample.at_ms.saturating_sub(high) < VENT_DECAY_MIN_MS)
        {
            self.pt_read_high = false;
            self.pt_low_run = None;
            return;
        }
        self.pt_low_run = match self.pt_low_run {
            Some((first, last))
                if sample.at_ms >= last && sample.at_ms - last <= VENT_SAMPLE_GAP_MS =>
            {
                Some((first, sample.at_ms))
            }
            // An older sample than the last one changes nothing.
            Some(run) if sample.at_ms < run.1 => Some(run),
            _ => Some((sample.at_ms, sample.at_ms)),
        };
    }
    /// The vent rule: the PT read high since `filled`, then every tank PT
    /// sample stayed low for [`VENT_LOW_HOLD_MS`] with no gap, while Vent
    /// stayed reported open.
    fn vent_complete(&self, now: u64) -> bool {
        let (Some(vent), Some((first, last)), Some(empty)) =
            (self.vent_open_since, self.pt_low_run, self.cell_empty_since)
        else {
            return false;
        };
        self.pt_read_high
            && self.watched(now)
            && self
                .reading(now)
                .is_some_and(|kg| kg.abs() <= VENT_CELL_EMPTY_KG)
            && last <= now
            && now - last <= VENT_SAMPLE_GAP_MS
            && last.saturating_sub(first.max(vent).max(empty)) >= VENT_LOW_HOLD_MS
    }
    #[cfg(test)]
    pub(crate) fn set_filled_for_test(&mut self, filled: bool) {
        self.set_filled(filled);
    }

    /// Locked, and the release condition held at the last reading.
    pub(crate) fn release_ready(&self) -> bool {
        self.locked && self.release_ready
    }
    /// Whether an operator may allow Nitrous again now: the release holds
    /// and the cell is still watched (live and not frozen; review M1).
    pub(crate) fn may_reopen(&self, now: u64) -> bool {
        self.release_ready() && self.watched(now)
    }
    /// The operator allows Nitrous again (Rylan, msg559: no automatic
    /// re-open; the release only allows this). Opens nothing. False when it
    /// may not ([`Self::may_reopen`]).
    pub(crate) fn reopen(&mut self, now: u64) -> bool {
        if !self.may_reopen(now) {
            return false;
        }
        self.locked = false;
        self.release_ready = false;
        self.below_since = None;
        self.above = 0;
        self.close = CloseTrack::default();
        self.persist();
        true
    }

    /// Switches the limit off for this fill, with or without a live reading
    /// (the switch is for a cell that acts up). False when it was on already.
    #[cfg(test)]
    pub(crate) fn ignore(&mut self, by: Option<String>, at_ms: u64, now: u64) -> bool {
        self.ignore_scoped(by, at_ms, now, false)
    }
    /// As [`Self::ignore`]; `until_watched` for a switch that is on only
    /// because the cell cannot be watched (see [`Ignore::until_watched`]).
    pub(crate) fn ignore_scoped(
        &mut self,
        by: Option<String>,
        at_ms: u64,
        now: u64,
        until_watched: bool,
    ) -> bool {
        if self.ignore.is_some() {
            return false;
        }
        self.ignore = Some(Ignore {
            by,
            at_ms,
            reading_kg: self.reading(now),
            until_watched,
        });
        true
    }
    /// Ends the switch; true when it was on.
    pub(crate) fn end_ignore(&mut self) -> bool {
        let was = self.ignore.take().is_some();
        if was {
            self.close = CloseTrack::default();
        }
        was
    }

    /// Whether the station closes a Nitrous it sees open (or opening) now.
    /// Never while a close is on its way (SEDSnet holds an actuator command,
    /// or a Nitrous close waits for its report). The first close of a lock
    /// goes then; one more only if SEDSnet gave up on an actuator command or
    /// the board was away since; never a third.
    pub(crate) fn close_due(&self, nitrous_open: bool, delivery: Delivery) -> bool {
        if !self.refuses_open() || !nitrous_open || !delivery.idle || delivery.close_pending {
            return false;
        }
        match self.close.sent_at {
            None => true,
            Some(_) => {
                !self.close.retried
                    && (delivery.gave_up > self.close.gave_up_at_send || self.close.away_since_send)
            }
        }
    }
    /// A Nitrous close went out for this lock (the fill pause's or the
    /// station's own); `gave_up` is SEDSnet's count then.
    pub(crate) fn close_sent(&mut self, now: u64, gave_up: u64) {
        if self.close.sent_at.is_some() {
            self.close.retried = true;
        } else {
            self.close.sent_at = Some(now);
        }
        self.close.gave_up_at_send = gave_up;
        self.close.away_since_send = false;
    }
    /// Whether the Nitrous report is fresh now: a stale one after a close
    /// means the board was away.
    pub(crate) fn note_report(&mut self, fresh: bool) {
        if self.close.sent_at.is_some() && !fresh {
            self.close.away_since_send = true;
        }
    }
    /// Whether a close for this lock went out already.
    pub(crate) fn closing(&self) -> bool {
        self.close.sent_at.is_some()
    }

    pub(crate) fn restore(&mut self, path: PathBuf) {
        self.path = Some(path.clone());
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Saved>(&bytes) {
                Ok(saved) => {
                    self.locked |= saved.locked;
                    self.filled |= saved.filled;
                }
                Err(error) => {
                    // Unreadable: a locked tank is the safe guess.
                    log::error!("Fill mass lock file unreadable ({error}); Nitrous stays locked");
                    self.locked = true;
                    self.filled = true;
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                log::error!("Fill mass lock file unreadable ({error}); Nitrous stays locked");
                self.locked = true;
                self.filled = true;
            }
        }
    }
    fn persist(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let result = (|| -> Result<(), String> {
            let bytes = serde_json::to_vec(&Saved {
                locked: self.locked,
                filled: self.filled,
            })
            .map_err(|e| e.to_string())?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let temporary = path.with_extension("upload");
            std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
            std::fs::rename(&temporary, &path).map_err(|e| e.to_string())
        })();
        if let Err(error) = &result {
            log::error!("Fill mass lock not saved: {error}");
        }
        self.persist_error = result.err();
    }
    #[cfg(test)]
    pub(crate) fn set_path_for_test(&mut self, path: PathBuf) {
        self.path = Some(path);
    }
}

/// The file that keeps a lock through a restart, beside the qualification
/// record of the station mode in force.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn lock_path() -> PathBuf {
    std::env::var_os("GS_GSE_QUALIFICATION")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_path())
        .with_file_name("fill_mass_lock.json")
}

/// Whether `cmd` would open Nitrous now: the toggle while Nitrous is not open
/// (the direction `telemetry_task::fill_output_packet` picks), a fill start,
/// or a sequence that opens it (valve self-test, fill and dump test).
pub(crate) fn opens_nitrous(state: &AppState, cmd: &TelemetryCommand) -> bool {
    use crate::rocket_commands::ActuatorBoardCommands as A;
    match cmd {
        TelemetryCommand::Nitrous => crate::telemetry_task::fill_output_packet(state, "Nitrous")
            .is_some_and(|(_, byte)| byte == A::NitrousOpen as u8),
        TelemetryCommand::StartFill
        | TelemetryCommand::FillWithRecording { .. }
        | TelemetryCommand::ValveSelfTest
        | TelemetryCommand::StartFillDumpTest => true,
        TelemetryCommand::FillDumpRequest { request } => opens_nitrous(state, request.plain()),
        TelemetryCommand::QueuedOperator { command, .. } => opens_nitrous(state, command),
        _ => false,
    }
}

/// Whether `cmd` starts a fill: Start fill (also queued, with a recording,
/// or as the fill and dump test's Start). A fill Resume sends Start fill.
pub(crate) fn starts_fill(cmd: &TelemetryCommand) -> bool {
    match cmd {
        TelemetryCommand::StartFill
        | TelemetryCommand::FillWithRecording { .. }
        | TelemetryCommand::StartFillDumpTest => true,
        TelemetryCommand::FillDumpRequest { request } => starts_fill(request.plain()),
        TelemetryCommand::QueuedOperator { command, .. } => starts_fill(command),
        _ => false,
    }
}

/// The reason a fill may not start now because the limit cannot be watched
/// (review H1); None while it is watched or the ignore switch is on.
pub(crate) fn start_unwatched_reason(lock: &MassLock, now: u64) -> Option<&'static str> {
    let rrls = crate::rrls::is_rrls();
    if lock.ignored().is_some() || lock.watched(now) {
        None
    } else if lock.frozen(now) {
        Some(if rrls {
            START_FROZEN_RRLS
        } else {
            START_FROZEN
        })
    } else {
        Some(if rrls {
            START_NOT_WATCHED_RRLS
        } else {
            START_NOT_WATCHED
        })
    }
}

/// The refusal for `cmd` while the limit locks Nitrous, or for a fill start
/// while the limit cannot be watched (takes the GSE lock).
pub(crate) fn refusal_now(state: &AppState, cmd: &TelemetryCommand) -> Option<&'static str> {
    lock_refusal_now(state, cmd).or_else(|| start_unwatched_now(state, cmd))
}

/// The refusal for `cmd` while the limit locks Nitrous (takes the GSE lock).
pub(crate) fn lock_refusal_now(state: &AppState, cmd: &TelemetryCommand) -> Option<&'static str> {
    // Cheap check first: most commands never open Nitrous.
    if !matches!(
        cmd,
        TelemetryCommand::Nitrous
            | TelemetryCommand::StartFill
            | TelemetryCommand::FillWithRecording { .. }
            | TelemetryCommand::ValveSelfTest
            | TelemetryCommand::StartFillDumpTest
            | TelemetryCommand::FillDumpRequest { .. }
            | TelemetryCommand::QueuedOperator { .. }
    ) {
        return None;
    }
    let refuses = state.gse.lock().unwrap().mass_lock.refuses_open();
    (refuses && opens_nitrous(state, cmd)).then_some(LOCKED_REASON)
}

/// The refusal for a fill start while the limit cannot be watched (takes the
/// GSE lock). The command policy gives it after its other refusals, so a
/// start that is refused anyway keeps that reason.
pub(crate) fn start_unwatched_now(
    state: &AppState,
    cmd: &TelemetryCommand,
) -> Option<&'static str> {
    if !starts_fill(cmd) {
        return None;
    }
    let rt = state.gse.lock().unwrap();
    start_unwatched_reason(&rt.mass_lock, rt.now())
}

/// A 50 kg cell reading from the DAQ (the telemetry path). Says it when the
/// lock comes or goes.
pub(crate) fn observe(state: &AppState, value: Option<f32>) {
    let change = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.mass_lock.observe(now, value)
    };
    match change {
        Change::Locked => state.add_notification_with_persistence(
            format!(
                "Fill mass limit: the 50 kg cell reads {:.2} kg, at or above {FILL_MASS_LIMIT_KG} kg ({TRIP_COUNT} readings in a row). Nitrous is closed and locked; once the mass is below {RELEASE_BELOW_KG} kg for {} s an operator can allow it again.",
                value.unwrap_or_default(),
                RELEASE_HOLD_MS / 1000
            ),
            true,
        ),
        Change::ReleaseReady => state.add_notification(format!(
            "Fill mass limit: the 50 kg cell read below {RELEASE_BELOW_KG} kg for {} s. Nitrous stays locked until an operator presses {REOPEN_LABEL}.",
            RELEASE_HOLD_MS / 1000
        )),
        Change::None => 0,
    };
}

/// Ends the ignore switch, with the reason in the notification.
pub(crate) fn end_ignore(state: &AppState, why: &str) {
    let ended = state.gse.lock().unwrap().mass_lock.end_ignore();
    if ended {
        state.add_notification(format!(
            "Fill mass limit in force again ({why}); the ignore switch is off."
        ));
    }
}

/// The station's own part, every sequence tick and before the sequences: a
/// running fill stops at the limit, and a Nitrous seen open while the limit
/// locks it is closed. Neither acts after a Launch (automatic actions are then
/// off) or while a tank overpressure holds the valves. True when the fill was
/// paused (the caller's tick ends there).
pub(super) fn tick(state: &Arc<AppState>, input: Inputs) -> bool {
    use crate::rocket_commands::ActuatorBoardCommands as A;
    let pending = state.get_pending_umbilical_valve_state(A::NitrousOpen as u8);
    let nitrous_pending_open = pending == Some(true);
    let gave_up = crate::telemetry_task::actuator_commands_gave_up();
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        // A fill that stops (paused, faulted, cancelled, done) ends the
        // ignore switch: it is for the fill it was switched on in.
        let filling = matches!(rt.engine.status.phase, Phase::FillSetup | Phase::Filling);
        let stopped = std::mem::replace(&mut rt.mass_lock.filling, filling) && !filling;
        // A switch that is on only because the cell could not be watched:
        // a fill session makes it that fill's; otherwise it ends once the
        // cell is watched again.
        // Only a fill makes it the fill's (a lock does not: a cell coming back
        // with one reading at the limit both is watched and locks).
        let session = filling || rt.engine.nitrous_session();
        let now = rt.now();
        let watched = rt.mass_lock.watched(now);
        if let Some(ignore) = rt.mass_lock.ignore.as_mut()
            && ignore.until_watched
        {
            if watched {
                rt.mass_lock.end_ignore();
                drop(rt);
                state.add_notification(
                    "Fill mass limit in force again (the 50 kg cell is watched again); the ignore switch is off.",
                );
                rt = state.gse.lock().unwrap();
            } else if session {
                ignore.until_watched = false;
            }
        }
        if stopped && rt.mass_lock.end_ignore() {
            drop(rt);
            state.add_notification(
                "Fill mass limit in force again (the fill stopped); the ignore switch is off.",
            );
            rt = state.gse.lock().unwrap();
        }
        // Nitrous open or a fill: the tank may hold nitrous until it is shown
        // empty again (review M3): a completed vent, a passed nitrogen test on
        // a low baseline, or the operator's reset of the operation checks
        // (`abort_clear::reset_qualification`).
        {
            let now = rt.now();
            let fresh = |v: &Option<ValveState>| {
                v.filter(|v| v.at_ms <= now && now - v.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS)
            };
            let reported_open = fresh(&rt.valves[4]).is_some_and(|v| v.open);
            let vent_open = fresh(&rt.valves[1]).is_some_and(|v| v.open);
            // A nitrogen test the engine passed itself (never a restored or
            // re-set `nitrogen_passed`: Cancel fill, a mode switch, cold flow).
            let passes = rt.engine.nitrogen_passes();
            let newly_passed =
                matches!(rt.mass_lock.nitrogen_passes.replace(passes), Some(seen) if passes > seen);
            if filling || reported_open || nitrous_pending_open {
                rt.mass_lock.set_filled(true);
                rt.mass_lock.vent_open_since = None;
            } else if rt.mass_lock.filled() {
                if !vent_open {
                    rt.mass_lock.vent_open_since = None;
                } else if rt.mass_lock.vent_open_since.is_none() {
                    rt.mass_lock.vent_open_since = Some(now);
                }
                let low_baseline = rt
                    .engine
                    .status
                    .baseline
                    .as_ref()
                    .is_some_and(|b| b.average_psi <= overpressure::TRUST_ZERO_PSI);
                if rt.mass_lock.vent_complete(now) || (newly_passed && low_baseline) {
                    rt.mass_lock.set_filled(false);
                }
            }
        }
        // A running fill while the limit cannot be watched (the 50 kg cell is
        // silent, railed or frozen) pauses, unless the ignore switch is on: a
        // fill does not start unwatched (review H1).
        if filling && rt.mass_lock.ignored().is_none() {
            let now = rt.now();
            if !rt.mass_lock.watched(now) {
                let why = if rt.mass_lock.frozen(now) {
                    "its reading is frozen"
                } else {
                    "it has no live reading"
                };
                let reason = format!(
                    "Fill stopped: the {FILL_MASS_LIMIT_KG} kg fill mass limit cannot be watched (the 50 kg cell: {why})"
                );
                let effects = pause_fill(&mut rt, input, &reason, gave_up);
                drop(rt);
                apply(state, effects);
                return true;
            }
        }
        if !rt.mass_lock.refuses_open() {
            return false;
        }
        if matches!(rt.engine.status.phase, Phase::FillSetup | Phase::Filling) {
            let reading = rt.mass_lock.reading(input.now_ms);
            let reason = match reading {
                Some(kg) => format!(
                    "Fill stopped at the fill mass limit of {FILL_MASS_LIMIT_KG} kg: the 50 kg cell reads {kg:.2} kg"
                ),
                None => format!(
                    "Fill stopped: the tank is locked at the fill mass limit of {FILL_MASS_LIMIT_KG} kg"
                ),
            };
            Some(pause_fill(&mut rt, input, &reason, gave_up))
        } else {
            let now = rt.now();
            let nitrous = rt.valves[4]
                .filter(|v| v.at_ms <= now && now - v.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS);
            rt.mass_lock.note_report(nitrous.is_some());
            let open = nitrous.is_some_and(|v| v.open) || nitrous_pending_open;
            drop(rt);
            if open {
                close_nitrous(state, now, pending == Some(false), gave_up);
            }
            None
        }
    };
    match effects {
        Some(effects) => {
            apply(state, effects);
            true
        }
        None => false,
    }
}

/// The limit's fill pause (at the limit, or unwatched). Its Nitrous close is
/// this lock's close: no automatic close follows it while it is delivered.
fn pause_fill(rt: &mut Runtime, input: Inputs, reason: &str, gave_up: u64) -> Effects {
    rt.fill_cutoff.reset();
    let effects = pause_for_failure(rt, input, reason);
    if effects.valves.contains(&(4, false)) {
        let now = rt.now();
        rt.mass_lock.close_sent(now, gave_up);
    }
    effects
}

fn close_nitrous(state: &Arc<AppState>, now: u64, close_pending: bool, gave_up: u64) {
    if !automatic_abort_allowed(state)
        || state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    {
        return;
    }
    let idle = state.topology_router.get().is_some_and(|router| {
        router
            .try_has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                "ACTUATOR_COMMAND",
            ))
            .is_ok_and(|pending| !pending)
    });
    let delivery = Delivery {
        idle,
        close_pending,
        gave_up,
    };
    let again = {
        let rt = state.gse.lock().unwrap();
        if !rt.mass_lock.close_due(true, delivery) {
            return;
        }
        rt.mass_lock.closing()
    };
    let generation = automatic_generation(state);
    match state
        .cmd_tx
        .try_send(TelemetryCommand::AutomaticNitrousClose { generation })
    {
        Ok(()) => {
            state.gse.lock().unwrap().mass_lock.close_sent(now, gave_up);
            state.add_notification_with_persistence(
                if again {
                    format!(
                        "Fill mass limit: Nitrous still reads open and the last close was not delivered (SEDSnet gave up or the Actuator Board was away); the station sends the close once more, the last time."
                    )
                } else {
                    format!(
                        "Fill mass limit: Nitrous was open with the tank at {FILL_MASS_LIMIT_KG} kg or more; the station is closing it."
                    )
                },
                true,
            );
        }
        Err(error) => log::error!("Fill mass limit: Nitrous close not queued: {error}"),
    }
}

/// The action policy while the limit locks Nitrous or cannot be watched: what
/// it refuses is shown disabled with the reason (a close stays available).
pub(super) fn decorate_policy(state: &AppState, rt: &Runtime, policy: &mut ActionPolicyMsg) {
    let refuses = rt.mass_lock.refuses_open();
    let unwatched = start_unwatched_reason(&rt.mass_lock, rt.now());
    if !refuses && unwatched.is_none() {
        return;
    }
    for control in &mut policy.controls {
        let cmd = match control.cmd.as_str() {
            "Nitrous" => TelemetryCommand::Nitrous,
            "StartFill" => TelemetryCommand::StartFill,
            "ValveSelfTest" => TelemetryCommand::ValveSelfTest,
            "StartFillDumpTest" => TelemetryCommand::StartFillDumpTest,
            _ => continue,
        };
        let reason = if refuses && opens_nitrous(state, &cmd) {
            Some(LOCKED_REASON)
        } else {
            // A start refused for another reason keeps that reason.
            unwatched.filter(|_| starts_fill(&cmd) && control.enabled)
        };
        if let Some(reason) = reason {
            control.enabled = false;
            control.disabled_reason = Some(reason.into());
            control.blink = BlinkMode::None;
            control.confirm = None;
        }
    }
}

/// `fill_mass_limit` in `GET /api/gse/status`: the state, its texts and the
/// switch, so that a client shows it without knowing the numbers.
pub(super) fn status(rt: &Runtime) -> serde_json::Value {
    let lock = &rt.mass_lock;
    let now = rt.now();
    let reading = lock.reading(now);
    let reading_text = reading.map_or("no live reading".to_owned(), |kg| format!("{kg:.2} kg"));
    let note = if lock.frozen(now) {
        Some(FROZEN_NOTE)
    } else if reading.is_none() {
        Some(NOT_WATCHED)
    } else {
        None
    };
    let may_reopen = lock.may_reopen(now);
    let rrls = crate::rrls::is_rrls();
    let reopen_available = may_reopen && !rrls;
    let reopen_unavailable = (lock.locked() && !reopen_available).then_some(if rrls {
        REOPEN_RRLS
    } else if !lock.release_ready() {
        REOPEN_UNAVAILABLE
    } else {
        REOPEN_NOT_WATCHED
    });
    let on = lock.ignored().is_some();
    let label = if on { SWITCH_OFF_LABEL } else { SWITCH_LABEL };
    let confirm = (!on).then(|| {
        let message = if fill_scope(rt) {
            format!(
                "The 50 kg cell reads {reading_text}. With the switch on, the {FILL_MASS_LIMIT_KG} kg fill stop and the Nitrous lock are off for this fill: nothing stops Nitrous at {FILL_MASS_LIMIT_KG} kg. The switch opens no valve; the overpressure protection and every other protection stay. It ends with Cancel fill, ABORT, the end or any stop of the fill (a pause included), a change of the fill source or a station restart."
            )
        } else {
            format!(
                "The 50 kg cell reads {reading_text}. With the switch on, the {FILL_MASS_LIMIT_KG} kg fill stop and the Nitrous lock are off until the cell is watched again (a live, moving reading); a fill started before then may run without them, and the switch is then that fill's. Nothing stops Nitrous at {FILL_MASS_LIMIT_KG} kg meanwhile. The switch opens no valve; the overpressure protection and every other protection stay. It also ends with Cancel fill, ABORT, any stop of that fill (a pause included), a change of the fill source or a station restart."
            )
        };
        serde_json::json!({
            "title": "Ignore the fill mass limit?",
            "message": message,
            "button": "Ignore the limit",
        })
    });
    serde_json::json!({
        "limit_kg": FILL_MASS_LIMIT_KG,
        "release_below_kg": RELEASE_BELOW_KG,
        "release_hold_s": RELEASE_HOLD_MS / 1000,
        "cell": "KG50",
        "reading_kg": reading,
        "watched": lock.watched(now),
        "note": note,
        "locked": lock.locked(),
        "ignored": lock.ignored(),
        "refuses_open": lock.refuses_open(),
        "reason": lock.refuses_open().then_some(if may_reopen { READY_REASON } else { LOCKED_REASON }),
        "release_ready": may_reopen,
        "reopen": {
            "label": REOPEN_LABEL,
            "path": "/api/gse/fill-mass-limit/reopen",
            "permission": "Nitrous",
            "shown": lock.locked(),
            "available": reopen_available,
            "unavailable_reason": reopen_unavailable,
            "confirm": {
                "title": "Allow Nitrous again?",
                "message": format!("The 50 kg cell reads {reading_text}, below {RELEASE_BELOW_KG} kg for {} s. Nitrous opens are allowed again; nothing opens now.", RELEASE_HOLD_MS / 1000),
                "button": REOPEN_LABEL,
            },
        },
        "ignored_notice": lock.ignored().map(|_| IGNORED_NOTICE),
        "storage_error": lock.persist_error,
        "switch": {
            "label": label,
            "on": on,
            "path": "/api/gse/fill-mass-limit/ignore",
            "permission": "Nitrous",
            "available": !rrls && (on || ignore_available(rt)),
            "unavailable_reason": if rrls {
                Some(IGNORE_RRLS)
            } else {
                (!on && !ignore_available(rt)).then_some(IGNORE_UNAVAILABLE)
            },
            "confirm": confirm,
        },
    })
}

pub(crate) const IGNORE_UNAVAILABLE: &str = "The fill mass limit can be ignored only while it locks Nitrous, during a fill, or while it cannot be watched.";

/// The switch goes on only while the limit locks Nitrous, a fill session
/// exists (a fill started and not cancelled or reset), or the limit cannot
/// be watched (the way to start a fill without it; review H1).
pub(crate) fn ignore_available(rt: &Runtime) -> bool {
    !crate::rrls::is_rrls() && (fill_scope(rt) || !rt.mass_lock.watched(rt.now()))
}

/// The limit locks Nitrous or a fill session exists: a switch turned on now
/// is for that fill.
fn fill_scope(rt: &Runtime) -> bool {
    rt.mass_lock.locked() || rt.engine.nitrous_session() || rt.engine.active()
}

pub(crate) const IGNORE_RRLS: &str = "Switch the fill mass limit on the main station.";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IgnoreRequest {
    pub(crate) ignore: bool,
}

/// `POST /api/gse/fill-mass-limit/ignore` `{"ignore": true|false}`: the same
/// permission as opening Nitrous. Opens and closes nothing.
pub(crate) async fn ignore_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<IgnoreRequest>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if !principal.allows_command_name("Nitrous") {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    if crate::rrls::is_rrls() {
        return (StatusCode::CONFLICT, IGNORE_RRLS).into_response();
    }
    let user = principal.username.clone();
    let (changed, reading, until_watched) = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        let reading = rt.mass_lock.reading(now);
        if request.ignore && rt.mass_lock.ignored().is_none() && !ignore_available(&rt) {
            return (StatusCode::CONFLICT, IGNORE_UNAVAILABLE).into_response();
        }
        let until_watched = !fill_scope(&rt);
        let changed = if request.ignore {
            rt.mass_lock.ignore_scoped(
                user.clone(),
                crate::telemetry_task::get_current_timestamp_ms(),
                now,
                until_watched,
            )
        } else {
            rt.mass_lock.end_ignore()
        };
        (changed, reading, until_watched)
    };
    let who = user.as_deref().unwrap_or("an operator");
    let reading = reading.map_or("no live reading".to_owned(), |kg| format!("{kg:.2} kg"));
    if changed {
        let text = if request.ignore {
            let scope = if until_watched {
                "until the 50 kg cell is watched again, or for a fill started before then"
            } else {
                "for this fill"
            };
            format!(
                "{IGNORED_NOTICE}: switched on by {who}, 50 kg cell {reading}. The {FILL_MASS_LIMIT_KG} kg stop and the Nitrous lock are off {scope}."
            )
        } else {
            format!("Fill mass limit in force again: switched back by {who}, 50 kg cell {reading}.")
        };
        log::warn!("{text}");
        state.add_notification_with_persistence(text, request.ignore);
        crate::sequences::refresh_action_policy_projection(&state);
    }
    let body = {
        let rt = state.gse.lock().unwrap();
        status(&rt)
    };
    Json(body).into_response()
}

/// `POST /api/gse/fill-mass-limit/reopen`: an operator allows Nitrous again
/// once the release condition holds (below 8.7 kg for 3 s). The same
/// permission as opening Nitrous. Opens and closes nothing.
pub(crate) async fn reopen_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if !principal.allows_command_name("Nitrous") {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    if crate::rrls::is_rrls() {
        return (StatusCode::CONFLICT, REOPEN_RRLS).into_response();
    }
    let reading = {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        let reading = rt.mass_lock.reading(now);
        if !rt.mass_lock.locked() {
            return Json(status(&rt)).into_response();
        }
        if !rt.mass_lock.reopen(now) {
            let why = if rt.mass_lock.release_ready() {
                REOPEN_NOT_WATCHED
            } else {
                REOPEN_UNAVAILABLE
            };
            return (StatusCode::CONFLICT, why).into_response();
        }
        reading
    };
    let who = principal.username.as_deref().unwrap_or("an operator");
    let reading = reading.map_or("no live reading".to_owned(), |kg| format!("{kg:.2} kg"));
    let text = format!("Fill mass limit: Nitrous allowed again by {who}, 50 kg cell {reading}.");
    log::warn!("{text}");
    state.add_notification_with_persistence(text, false);
    crate::sequences::refresh_action_policy_projection(&state);
    let body = {
        let rt = state.gse.lock().unwrap();
        status(&rt)
    };
    Json(body).into_response()
}

/// Test only: 4 s of moving readings at 7.5 kg (the release condition). The
/// station clock is left at the last reading (the cell still watched).
#[cfg(test)]
pub(crate) fn release_for_test(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    let start = rt.now();
    for i in 0..80u64 {
        let t = start + i * 50;
        rt.test_now_ms = Some(t);
        rt.mass_lock.observe(t, Some(7.5 + (i % 7) as f32 * 0.001));
    }
}

/// Test only: 4 s of moving readings at `kg` ending at the station's now
/// (the limit watched for the next 2 s of the station clock).
#[cfg(test)]
pub(crate) fn watch_for_test(state: &AppState, kg: f32) {
    let mut rt = state.gse.lock().unwrap();
    let end = rt.now();
    for i in 0..80u64 {
        let t = end.saturating_sub((79 - i) * 50);
        rt.mass_lock.observe(t, Some(kg + (i % 7) as f32 * 0.001));
    }
}

/// Test only: valid readings of `kg` until the lock trips.
#[cfg(test)]
pub(crate) fn trip_for_test(state: &AppState, kg: f32) {
    for _ in 0..TRIP_COUNT {
        observe(state, Some(kg));
    }
}

#[cfg(test)]
#[path = "mass_lock/tests.rs"]
mod tests;
