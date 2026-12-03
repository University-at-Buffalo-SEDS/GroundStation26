//! Tank overpressure protection on the valve-board psi lane.
//!
//! Independent of every sequence, mode (HITL, test-fire, flight) and
//! pause/hold state before Launch:
//! - at or above `overpressure_relief_psi` (default 850): close Nitrous, close
//!   Nitrogen, open Dump, open Vent, send the Actuator Board overpressure
//!   abort (automatic ACTUATOR_COMMAND 16, all AB outputs off), and latch an
//!   error;
//! - at or above `overpressure_abort_psi` (default 950): additionally open the
//!   main (pilot) valve, and send the Actuator Board overpressure abort at once
//!   if this latch has not sent it yet. After `overpressure_pilot_ms` (default
//!   3 s) the station commands the pilot closed and then dispatches an
//!   automatic Abort. The broadcast Abort is sent only after the pilot window,
//!   so neither the station's own abort fence (which refuses non-relief
//!   outputs once the abort latch is set) nor the Valve Board's abort safe
//!   state (which closes the pilot) can cut the window short. The Actuator
//!   Board command is AB-only and never touches the main valve, so it does
//!   not wait for the window.
//!
//! A threshold counts only when readings stay at or above it for
//! `SUSTAIN_MS`. A physically impossible step between readings (an
//! unconnected, floating transducer) is a sensor fault, reported to the
//! operator and in the status, never a trip; readings must then settle for
//! `SETTLE_MS` before they count again. The Valve Board applies the same rules.
//!
//! A reading must also be trusted ("alive") before it can trip; the Valve
//! Board applies the same rule. Trust is lost on the first reading after the
//! station starts or after a gap longer than the freshness window (what a
//! Valve Board reboot looks like here), on any invalid reading (NaN, negative,
//! or at the `FULL_SCALE_PSI` clamp), on an implausible step and on a Valve
//! Board sensor report (F, S, I, U). It is judged on a low-passed trend (the PT
//! reads with up to 20 psi of noise) and earned by (A) a stable window with
//! the trend at or above the floor (`TRUST_STABLE_MS`, the trend never more
//! than `TRUST_STABLE_DROP_PSI` below its highest), (B) the trend at or below
//! `TRUST_ZERO_PSI`, or (C) the trend below `TRUST_FLOOR_PSI` unless the first
//! reading after that start was above the abort pressure. The earning reading
//! restarts the sustain. While untrusted nothing automatic acts on the
//! pressure; the supply close below is not an abort. An untrusted reading at or above relief for
//! `SUSTAIN_MS` only closes Nitrous and Nitrogen and tells the operator: no
//! relief, no Actuator Board abort, no main valve, no Abort. A disconnected
//! transducer reads full scale at power-up and fades to 0: its fade restarts
//! the window, so it earns trust only at about 0 psi.
//!
//! Once Launch is admitted or Fire is committed (T0 onward) the main valve is
//! already open for firing: the monitor only logs and alarms, never commands.
//! The latch never re-closes anything automatically; the operator
//! acknowledges it after a fresh reading is back below the relief pressure.
use super::*;
pub(crate) mod watch;

/// A threshold trips only when every counted valve-board reading has stayed
/// at or above it for this long, measured on capture timestamps (about 13
/// samples at 50 Hz), so it does not depend on the sample rate. Real tank
/// pressure rises over seconds; a floating (unconnected) transducer input or a
/// solenoid switching glitch lasts tens of milliseconds. A gap longer than
/// this between readings restarts the timer. Same value as the Valve Board.
pub(crate) const SUSTAIN_MS: u64 = 250;
/// A step larger than `MAX_STEP_PSI` per `STEP_MS` (7500 psi/s) between
/// consecutive readings is not tank pressure. It resets the trip timers and
/// raises an implausible-sensor fault, never a trip. Same as the Valve Board.
pub(crate) const MAX_STEP_PSI: f32 = 150.0;
pub(crate) const STEP_MS: u64 = 20;
/// After an implausible step readings count again only once this long has
/// passed with no further implausible step, so a glitch that sits high for a
/// few samples cannot trip. Same as the Valve Board.
pub(crate) const SETTLE_MS: u64 = 1_000;
/// A sensor fault stays reported to the operator this long after the last
/// implausible step, and is notified at most once per this interval.
const SENSOR_FAULT_SHOW_MS: u64 = 60_000;
/// A Valve Board "sensor stale" report within this long of the board
/// (re)connecting describes the outage or its restart, which the board-offline
/// alert already covers, so it is recorded but not raised as a warning.
const SENSOR_STALE_RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
/// Likewise a "sensor stale" report while the Valve Board applies a recover
/// or resync (recorded, shown in the GSE panel, not raised as a warning).
const SENSOR_STALE_RECOVERY_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
/// A sample older than this is stale and neither counts nor clears a streak.
const FRESH_MS: u64 = 2000;
/// Trust floor, route (C): 750 psi is the N2O supply regulator setting, and a
/// fill climbs through it from below. Lowered to the relief pressure when a
/// lower relief is configured. Same value as the Valve Board.
pub(crate) const TRUST_FLOOR_PSI: f32 = 750.0;
/// Trust is judged on the trend, not on single samples: the PT reads with up
/// to 20 psi of noise, connected or floating. The trend is a first-order
/// low-pass of the valid readings with this time constant (about 12 samples
/// at 50 Hz), restarted from the reading after any trust loss.
pub(crate) const TRUST_FILTER_MS: u64 = 250;
/// Route (A): this long of valid readings with no implausible step, the trend
/// at or above the floor and never more than `TRUST_STABLE_DROP_PSI` below its
/// highest in the window. Three times the implausible settle, far longer than
/// a 2-3 sample solenoid spike. 30 psi is 1.5 times the 20 psi peak noise on a
/// trend whose own noise is a few psi; over 3 s it is 10 psi/s, so only a fade
/// slower than that above relief (a time constant over about 85 s) would look
/// stable. Below the floor (C) applies instead; an exponential fade's tail
/// near 0 looks stable. Same values as the Valve Board.
pub(crate) const TRUST_STABLE_MS: u64 = 3_000;
pub(crate) const TRUST_STABLE_DROP_PSI: f32 = 30.0;
/// Route (B): an empty tank read with its 20 psi of noise. The only route
/// below the floor when the first reading after a start was above abort.
pub(crate) const TRUST_ZERO_PSI: f32 = 30.0;
/// A second implausible step within this long of the previous one is the
/// signature of a floating (disconnected) input, not a single glitch.
const FLOATING_REPEAT_MS: u64 = 5_000;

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
    first_at_ms: u64,
    notified_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Monitor {
    last_sample_at: Option<u64>,
    /// Last fresh reading, the reference for the plausible-rate check.
    last_valid: Option<Sample>,
    /// Capture time since which readings stayed at or above each threshold.
    relief_since: Option<u64>,
    abort_since: Option<u64>,
    /// Capture time of the last implausible step while readings settle.
    settle_from: Option<u64>,
    pub(crate) sensor_fault: Option<SensorFault>,
    pub(crate) latch: Option<Latch>,
    /// The Valve Board's own latch, from its WARNING reports.
    pub(crate) board: Option<BoardReport>,
    /// The Valve Board's latest sensor fault report (F invalid, S stale,
    /// I implausible), shown to the operator; never a trip.
    pub(crate) board_sensor: Option<BoardReport>,
    board_ack_at: Option<u64>,
    /// The series climbed plausibly from below the trust floor with no invalid
    /// reading, gap, implausible step or board sensor report since: only then
    /// may a reading trip relief or abort.
    pub(crate) trusted: bool,
    /// The untrusted supply close ran for this excursion above relief.
    untrusted_acted: bool,
    /// Capture time of the last invalid reading (NaN, negative, full scale).
    pub(crate) invalid_at: Option<u64>,
    /// The first reading after the start (station start or a gap) was seen.
    startup_seen: bool,
    /// It was above the abort pressure: trust only by (A) or (B).
    startup_high: bool,
    /// Route (A) window: its start and the highest trend in it.
    window: Option<(u64, f32)>,
    /// Low-passed valid readings (`TRUST_FILTER_MS`); None after trust loss.
    pub(crate) trend: Option<f32>,
    /// Why trust was last lost; None before any loss (station start).
    cause: Option<UntrustCause>,
    last_implausible_at: Option<u64>,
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
const BOARD_FRESH_MS: u64 = 5_000;
/// A report already in flight when the operator acknowledged does not relatch.
const BOARD_ACK_SETTLE_MS: u64 = 3_000;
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

/// The monitor and everything it decides from, beside the GSE lock: other work
/// holds that lock across disk writes, and protection waits for none. The
/// monitor lock is a leaf; `turn` keeps decisions and their packets in one
/// order and is held over nothing but those.
#[derive(Clone, Default)]
pub struct Protection(Arc<Shared>);
#[derive(Default)]
struct Shared {
    monitor: Mutex<Monitor>,
    published: Mutex<Option<Published>>,
    owed: Mutex<Vec<Owed>>,
    turn: Mutex<()>,
    watch: watch::Watch,
    /// The Valve Board tank PT trust, for the tank-source rule
    /// (`htfp_live::tank_source::VbTrust` as u8): written with the monitor
    /// held, read without any lock.
    tank_source_trust: std::sync::atomic::AtomicU8,
}
/// What a decision does to the runtime. Whoever takes the GSE lock next finds
/// it done, so no automatic owner acts after the monitor owns the valves.
struct Owed {
    retire: Option<String>,
    status: Option<String>,
}
/// What the runtime says, as of the last release of the GSE lock.
#[derive(Clone, Copy)]
struct Published {
    clock: Instant,
    #[cfg(test)]
    test_now_ms: Option<u64>,
    sample: Option<Sample>,
    thresholds: Thresholds,
}
impl Published {
    fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.test_now_ms {
            return now;
        }
        sequence_clock_ms(
            self.clock.elapsed().as_millis() as u64,
            crate::simulation_clock_ms(),
        )
    }
}
fn leaf<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
impl Protection {
    pub(super) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(super) fn publish(&self, rt: &Runtime) {
        *leaf(&self.0.published) = Some(Published {
            clock: rt.clock,
            #[cfg(test)]
            test_now_ms: rt.test_now_ms,
            sample: rt.valve_pressure,
            thresholds: Thresholds::from_config(&rt.engine.config),
        });
    }
    pub(super) fn adopt(&self, rt: &mut Runtime) {
        let owed = std::mem::take(&mut *leaf(&self.0.owed));
        for owed in owed {
            let now = rt.now();
            if let Some(message) = owed.retire {
                retire_automation(rt, now, &message);
            }
            if let Some(status) = owed.status {
                rt.engine.status.message = status;
            }
        }
    }
    fn published(&self) -> Published {
        leaf(&self.0.published).expect("published when the owner was made")
    }
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Monitor> {
        leaf(&self.0.monitor)
    }
    pub(crate) fn latched(&self) -> bool {
        self.lock().latched()
    }
    pub(crate) fn owns_valves(&self) -> bool {
        self.lock().owns_valves()
    }
    pub(crate) fn board_owns(&self, now: u64) -> bool {
        self.lock().board_owns(now)
    }
    /// The Valve Board tank PT trust as the fire tank-source rule reads it:
    /// one atomic load, never waits.
    pub(crate) fn tank_source_trust(&self) -> crate::htfp_live::tank_source::VbTrust {
        crate::htfp_live::tank_source::VbTrust::from_u8(
            self.0
                .tank_source_trust
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }
    /// Publish the monitor's trust for the tank-source rule. Called with the
    /// monitor held, after every decision and board sensor report.
    fn note_trust(&self, monitor: &Monitor) {
        use crate::htfp_live::tank_source::VbTrust;
        let trust = match monitor.untrusted_reason() {
            None => VbTrust::Trusted,
            Some(UntrustCause::Startup) => VbTrust::Startup,
            Some(UntrustCause::Stale) => VbTrust::Stale,
            Some(UntrustCause::Floating) => VbTrust::Floating,
            Some(UntrustCause::Invalid) => VbTrust::Invalid,
            Some(UntrustCause::Implausible) => VbTrust::Implausible,
            Some(UntrustCause::ValveBoardUntrusted) => VbTrust::ValveBoardUntrusted,
        };
        self.0
            .tank_source_trust
            .store(trust as u8, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn settling(&self) -> bool {
        self.lock().settling()
    }
}

/// A capture inside the freshness window, valid or not.
fn current(sample: Option<Sample>, now: u64) -> Option<Sample> {
    sample.filter(|s| s.at_ms <= now && now - s.at_ms <= FRESH_MS)
}
fn fresh(sample: Option<Sample>, now: u64) -> Option<Sample> {
    current(sample, now).filter(|s| valid_psi(s.value))
}

impl Monitor {
    /// Count each new fresh sample once. Returns the sustained level.
    // Safety catalog (About safety): overpressure-debounce, overpressure-plausibility. Keep backend/src/safety_catalog_rules.rs in step.
    pub(crate) fn observe(&mut self, sample: Option<Sample>, now: u64, t: &Thresholds) -> Level {
        // No valid reading for longer than the freshness window: like the
        // board's stale fault, trust is lost. (Before any reading the series
        // is untrusted already.)
        if self
            .last_valid
            .is_some_and(|last| now.saturating_sub(last.at_ms) > FRESH_MS)
        {
            self.lose_trust(UntrustCause::Stale);
            self.startup_seen = false;
        }
        let Some(sample) = current(sample, now) else {
            return Level::Normal;
        };
        if self.last_sample_at.is_some_and(|last| sample.at_ms <= last) {
            return Level::Normal;
        }
        self.last_sample_at = Some(sample.at_ms);
        if !valid_psi(sample.value) {
            // Railed, NaN or negative: a sensor fault, never pressure.
            self.lose_trust(UntrustCause::Invalid);
            self.invalid_at = Some(sample.at_ms);
            self.relief_since = None;
            self.abort_since = None;
            return Level::Normal;
        }
        if self
            .last_valid
            .is_some_and(|last| sample.at_ms - last.at_ms > FRESH_MS)
        {
            // A gap: the Valve Board may have restarted.
            self.lose_trust(UntrustCause::Stale);
            self.startup_seen = false;
        }
        if !self.startup_seen {
            self.startup_seen = true;
            self.startup_high = sample.value > t.abort_psi;
        }
        let previous = self.last_valid.replace(sample);
        let gap = previous.map(|p| sample.at_ms - p.at_ms);
        let mut implausible = false;
        if let (Some(p), Some(gap)) = (previous, gap) {
            let limit = MAX_STEP_PSI * gap.max(STEP_MS) as f32 / STEP_MS as f32;
            if (sample.value - p.value).abs() > limit {
                implausible = true;
                let repeated = self
                    .last_implausible_at
                    .is_some_and(|at| sample.at_ms - at <= FLOATING_REPEAT_MS);
                self.last_implausible_at = Some(sample.at_ms);
                self.lose_trust(if repeated {
                    UntrustCause::Floating
                } else {
                    UntrustCause::Implausible
                });
                self.settle_from = Some(sample.at_ms);
                let fault = self.sensor_fault.get_or_insert(SensorFault {
                    from_psi: p.value,
                    to_psi: sample.value,
                    step_ms: gap,
                    at_ms: sample.at_ms,
                    count: 0,
                    first_at_ms: sample.at_ms,
                    notified_at_ms: None,
                });
                fault.from_psi = p.value;
                fault.to_psi = sample.value;
                fault.step_ms = gap;
                fault.at_ms = sample.at_ms;
                fault.count = fault.count.saturating_add(1);
            }
        }
        // The trend: a first-order low-pass on capture time, restarted from
        // this reading after any trust loss.
        let trend = match (self.trend, gap) {
            (Some(trend), Some(gap)) => {
                let dt = gap.max(1) as f32;
                trend + (sample.value - trend) * dt / (TRUST_FILTER_MS as f32 + dt)
            }
            _ => sample.value,
        };
        self.trend = Some(trend);
        // Route (A) window: restarts at an implausible step and whenever the
        // trend falls more than the tolerance below its highest in the window.
        self.window = match self.window {
            Some((from, max)) if !implausible && trend >= max - TRUST_STABLE_DROP_PSI => {
                Some((from, max.max(trend)))
            }
            _ => Some((sample.at_ms, trend)),
        };
        if self
            .settle_from
            .is_some_and(|from| sample.at_ms - from >= SETTLE_MS)
        {
            self.settle_from = None;
        }
        if self.settle_from.is_some() {
            self.relief_since = None;
            self.abort_since = None;
            return Level::Normal;
        }
        let restart = gap.is_none_or(|gap| gap > SUSTAIN_MS);
        let sustained = |since: &mut Option<u64>, over: bool| {
            if !over {
                *since = None;
                return false;
            }
            if since.is_none() || restart {
                *since = Some(sample.at_ms);
            }
            since.is_some_and(|from| sample.at_ms - from >= SUSTAIN_MS)
        };
        // Trust is earned only here, on a settled, plausible reading, all on
        // the trend. The sustain then starts afresh on trusted readings;
        // trips themselves stay on raw readings.
        let floor = TRUST_FLOOR_PSI.min(t.relief_psi);
        let stable = self
            .window
            .is_some_and(|(from, _)| sample.at_ms - from >= TRUST_STABLE_MS);
        if !self.trusted
            && ((trend >= floor && stable)
                || trend <= TRUST_ZERO_PSI
                || (!self.startup_high && trend < floor))
        {
            self.trusted = true;
            self.cause = None;
            self.startup_high = false;
            self.relief_since = None;
            self.abort_since = None;
        }
        if trend < t.relief_psi {
            self.untrusted_acted = false;
        }
        let relief = sustained(&mut self.relief_since, sample.value >= t.relief_psi);
        let abort = sustained(&mut self.abort_since, sample.value >= t.abort_psi);
        if !self.trusted {
            if relief && !self.untrusted_acted && self.latch.is_none() {
                self.untrusted_acted = true;
                return Level::Untrusted(sample.value);
            }
            return Level::Normal;
        }
        if let Some(latch) = &mut self.latch {
            latch.peak_psi = latch.peak_psi.max(sample.value);
        }
        if abort {
            Level::Abort(sample.value)
        } else if relief {
            Level::Relief(sample.value)
        } else {
            Level::Normal
        }
    }
    /// Why tank overpressure protection is degraded, if it is: the station
    /// does not trust the tank pressure after a reading or a Valve Board
    /// sensor report, so a real overpressure would only close the supplies.
    /// Clears only on fresh, trusted data. Nothing seen yet (no Valve Board)
    /// is not degraded protection; the fill prerequisites refuse that.
    // Safety catalog (About safety): overpressure-degraded. Keep backend/src/safety_catalog_rules.rs in step.
    pub(crate) fn degraded(&self, now: u64) -> Option<String> {
        if self.trusted || (self.last_sample_at.is_none() && self.board_sensor.is_none()) {
            return None;
        }
        let board = self
            .board_sensor
            .as_ref()
            .filter(|b| now.saturating_sub(b.at_ms) <= SENSOR_FAULT_SHOW_MS);
        let why = if self.settling() {
            "the tank pressure made an implausible step (transducer disconnected or floating?)"
                .to_string()
        } else if self.invalid_at.is_some() && self.invalid_at == self.last_sample_at {
            "the tank pressure reading is invalid (NaN, negative or at the 2000 psi clamp)"
                .to_string()
        } else if self
            .last_valid
            .is_none_or(|last| now.saturating_sub(last.at_ms) > FRESH_MS)
        {
            "no fresh tank pressure reading".to_string()
        } else if let Some(b) = board {
            format!(
                "the Valve Board reports its tank pressure sensor {}",
                match b.code {
                    'F' => "invalid",
                    'S' => "stale",
                    'I' => "implausible or disconnected",
                    _ => "untrusted",
                }
            )
        } else if self.startup_high {
            format!(
                "the tank pressure started above the abort pressure and must hold stable for {} s or reach about 0 psi",
                TRUST_STABLE_MS as f64 / 1000.0
            )
        } else {
            format!(
                "the tank pressure is not trusted yet (it must hold stable for {} s, or read below {TRUST_FLOOR_PSI:.0} psi)",
                TRUST_STABLE_MS as f64 / 1000.0
            )
        };
        Some(format!(
            "{DEGRADED_PREFIX}: {why}. Nitrous fill, N2 pressurisation and Turbocharge are refused until it is trusted again; Abort, vent and dump stay available."
        ))
    }
    /// Trust already earned (a fill climbed through the floor), for tests
    /// that start mid-session.
    #[cfg(test)]
    pub(crate) fn trust_for_test(&mut self) {
        self.trusted = true;
        self.startup_seen = true;
    }
    /// Invalid, stale or implausible readings, or a board sensor report: the
    /// series is no longer alive.
    pub(crate) fn lose_trust(&mut self, cause: UntrustCause) {
        self.trusted = false;
        self.window = None;
        self.trend = None;
        self.cause = Some(cause);
    }
    /// Why the tank PT is not trusted now (None while trusted).
    /// Why the tank PT is not trusted now (None while trusted). The cause of
    /// the last trust loss wins; `Startup` only when there was none (the
    /// first readings after the station started).
    pub(crate) fn untrusted_reason(&self) -> Option<UntrustCause> {
        (!self.trusted).then(|| self.cause.unwrap_or(UntrustCause::Startup))
    }
    /// Readings are settling after an implausible step: they are neither
    /// trip nor acknowledgement evidence.
    pub(crate) fn settling(&self) -> bool {
        self.settle_from.is_some()
    }
    /// The station's sensor fault while it is still recent.
    pub(crate) fn sensor_fault_recent(&self, now: u64) -> Option<&SensorFault> {
        self.sensor_fault
            .as_ref()
            .filter(|f| self.settling() || now.saturating_sub(f.at_ms) <= SENSOR_FAULT_SHOW_MS)
    }
    /// Operator notice for a new implausible step, at most once a minute.
    fn take_sensor_notice(&mut self, now: u64) -> Option<String> {
        let fault = self.sensor_fault.as_mut()?;
        if fault.at_ms != self.settle_from? {
            return None;
        }
        if fault
            .notified_at_ms
            .is_some_and(|at| now.saturating_sub(at) < SENSOR_FAULT_SHOW_MS)
        {
            return None;
        }
        fault.notified_at_ms = Some(now);
        Some(sensor_fault_message(fault))
    }
    pub(crate) fn latched(&self) -> bool {
        self.latch.is_some()
    }
    /// The latch owns the valves: no sequence, hold or correction may run.
    pub(crate) fn owns_valves(&self) -> bool {
        self.latch.as_ref().is_some_and(|l| l.relief_commanded)
    }
    /// The Valve Board latch holds dump and vent open right now.
    pub(crate) fn board_owns(&self, now: u64) -> bool {
        self.board.as_ref().is_some_and(|b| {
            matches!(b.code, 'R' | 'P' | 'A') && now.saturating_sub(b.at_ms) <= BOARD_FRESH_MS
        })
    }
}

/// Start of the degraded-protection alarm text and of the fill pause reason.
pub(crate) const DEGRADED_PREFIX: &str = "Tank overpressure protection degraded";

/// Commands that would raise the tank pressure: refused while protection is
/// degraded. Abort, vent, dump, supply closes, pause and cancel never are.
fn raises_tank_pressure(cmd: &TelemetryCommand) -> bool {
    matches!(
        cmd,
        TelemetryCommand::StartFill
            | TelemetryCommand::FillWithRecording { .. }
            | TelemetryCommand::NitrogenTest
            | TelemetryCommand::Turbocharge
    )
}
/// The refusal for `cmd` while tank overpressure protection is degraded.
pub(crate) fn degraded_refusal(rt: &Runtime, cmd: &TelemetryCommand) -> Option<String> {
    if !raises_tank_pressure(cmd) {
        return None;
    }
    rt.overpressure.lock().degraded(rt.now())
}
/// Raise or clear the persistent "protection degraded" status row. Called on
/// every GSE tick, after the monitor has judged the latest readings.
pub(crate) fn publish_degraded(state: &AppState) {
    use crate::alert_conditions::{ConditionState, Key};
    let reason = {
        let rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.overpressure.lock().degraded(now)
    };
    let key = Key::TankOverpressureProtectionDegraded;
    let active = state.alert_conditions.current_state(key) == Some(ConditionState::Active);
    let at_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match reason {
        Some(message) if !active => {
            log::warn!("{message}");
            let _ = crate::alert_condition_runtime::observe(
                state,
                key,
                ConditionState::Active,
                message,
                at_ms,
            );
        }
        None if active => {
            let _ = crate::alert_condition_runtime::observe(
                state,
                key,
                ConditionState::Resolved,
                "Tank overpressure protection restored: the tank pressure is trusted again".into(),
                at_ms,
            );
        }
        _ => {}
    }
}

pub(crate) fn sensor_fault_message(fault: &SensorFault) -> String {
    format!(
        "Tank pressure sensor implausible or not connected: valve-board reading jumped {:.0} -> {:.0} psi in {} ms. Overpressure protection ignores readings until they settle; this is not an overpressure.",
        fault.from_psi, fault.to_psi, fault.step_ms
    )
}

/// Launch admitted (T-clock sticky inhibit) or in flight.
fn launched(state: &AppState, inhibited: bool) -> bool {
    inhibited
        || matches!(
            state.local_flight_state_snapshot(),
            FlightState::Launch
                | FlightState::Ascent
                | FlightState::Coast
                | FlightState::Apogee
                | FlightState::Descent
                | FlightState::Reefing
                | FlightState::InFlight
                | FlightState::Landed
                | FlightState::Recovery
        )
}
/// T0 and after: alarms only. Test-fire Fire commitment is T0 too. With the
/// Launches admitted so far, to be compared when it is acted on. None while a
/// Launch is being saved: whether it is one is not decided yet.
fn burning(state: &AppState) -> Option<(bool, u64)> {
    let launches = state.gse.abort.launches()?;
    let inhibited = automatic_abort::launch_inhibited(state)?;
    Some((
        launched(state, inhibited) || state.gse.abort.fire_committed(),
        launches,
    ))
}

const RELIEF: [(usize, bool); 4] = [(4, false), (3, false), (2, true), (1, true)];
/// ACTUATOR_COMMAND payload (with the automatic-origin tag) that puts the
/// Actuator Board in its Abort safe state before Launch. Only the AB handles
/// ACTUATOR_COMMAND, so the Valve Board (and its main-valve window) is never
/// touched by it.
pub(crate) const AB_ABORT_PAYLOAD: u8 = ActuatorBoardCommands::OverpressureAbort as u8 | 0x80;

/// Retire every automatic owner so nothing re-closes the relief path.
fn retire_automation(rt: &mut Runtime, now: u64, message: &str) {
    if let Some(mut controller) = rt.fill_trim.take() {
        controller.cancel();
    }
    if rt.turbocharge.take().is_some() {
        rt.turbo_evidence = None;
    }
    cold_flow::retire_for_overpressure(rt);
    rt.fill_cutoff.reset();
    if !crate::runtime_mode::is_hitl() {
        rt.operational.running = false;
        rt.operational.target_reached = None;
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
    }
    // Engine Fault, but its own relief outputs are replaced below.
    let _ = rt.engine.fault(now, message);
    rt.engine.claimed = true;
    rt.progress.complete(
        crate::sequence_progress_projection::TerminalProof::Failed {
            message: message.into(),
        },
        crate::sequence_progress_service::now_ms(),
    );
}

/// One decision of the monitor: what to send now, and what the runtime and the
/// operator are told afterwards.
#[derive(Default)]
struct Step {
    /// Retire every automatic owner, for this reason.
    retire: Option<String>,
    /// Engine status text.
    status: Option<String>,
    /// The relief outputs are commanded for the first time.
    relief: bool,
    valves: Vec<(usize, bool)>,
    /// The Actuator Board overpressure abort goes with the valves.
    ab_abort: bool,
    /// The automatic Abort follows the valves.
    abort: bool,
    /// Shown for the valve effects (persistent while the engine is faulted).
    notification: Option<String>,
    /// Shown until acknowledged.
    alarms: Vec<String>,
}
impl Step {
    fn is_empty(&self) -> bool {
        !self.relief
            && self.retire.is_none()
            && self.status.is_none()
            && self.valves.is_empty()
            && !self.ab_abort
            && !self.abort
            && self.notification.is_none()
            && self.alarms.is_empty()
    }
}
impl Monitor {
    /// Decide on one sample (or on time alone, without one).
    // Safety catalog (About safety): overpressure-relief, overpressure-abort, overpressure-after-t0. Keep backend/src/safety_catalog_rules.rs in step.
    fn decide(
        &mut self,
        sample: Option<Sample>,
        now: u64,
        thresholds: &Thresholds,
        burn: bool,
    ) -> Step {
        let mut step = Step::default();
        let level = self.observe(sample, now, thresholds);
        if let Some(notice) = self.take_sensor_notice(now) {
            log::warn!("{notice}");
            step.alarms.push(notice);
        }
        match (self.latch.clone(), level) {
            (None, Level::Relief(psi) | Level::Abort(psi)) => {
                let abort_level = matches!(level, Level::Abort(_));
                let threshold = if abort_level {
                    thresholds.abort_psi
                } else {
                    thresholds.relief_psi
                };
                if burn {
                    let message = format!(
                        "Tank overpressure during launch: {psi:.0} psi > {threshold:.0}. No automatic valve action: the main valve is already open for firing."
                    );
                    log::error!("{message}");
                    self.latch = Some(Latch {
                        peak_psi: psi,
                        threshold_psi: threshold,
                        at_ms: now,
                        message: message.clone(),
                        relief_commanded: false,
                        abort: AbortStage::NotRequired,
                        ab_abort_sent: false,
                    });
                    step.alarms.insert(0, message);
                } else {
                    let message = format!(
                        "Tank overpressure: {psi:.0} psi > {:.0}",
                        thresholds.relief_psi
                    );
                    log::error!("{message}; closing supplies and opening dump and vent");
                    step.retire = Some(message.clone());
                    step.valves = RELIEF.to_vec();
                    let stage = if abort_level {
                        step.valves.push((0, true));
                        AbortStage::PilotOpen {
                            until_ms: now + thresholds.pilot_ms,
                        }
                    } else {
                        AbortStage::NotRequired
                    };
                    let notice = if abort_level {
                        format!(
                            "{message}. Supplies closed, dump and vent open; {psi:.0} psi >= {:.0}: main valve open for {} s, then Abort.",
                            thresholds.abort_psi,
                            thresholds.pilot_ms as f64 / 1000.0
                        )
                    } else {
                        format!(
                            "{message}. Supplies closed, dump and vent open. Acknowledge after pressure drops."
                        )
                    };
                    step.status = Some(notice.clone());
                    self.latch = Some(Latch {
                        peak_psi: psi,
                        threshold_psi: thresholds.relief_psi,
                        at_ms: now,
                        message,
                        relief_commanded: true,
                        abort: stage,
                        ab_abort_sent: false,
                    });
                    step.notification = Some(notice);
                    step.ab_abort = true;
                }
            }
            (Some(latch), Level::Abort(psi)) if latch.abort == AbortStage::NotRequired => {
                if latch.relief_commanded && !burn {
                    let message = format!(
                        "Tank overpressure: {psi:.0} psi >= {:.0}: main valve open for {} s, then Abort",
                        thresholds.abort_psi,
                        thresholds.pilot_ms as f64 / 1000.0
                    );
                    log::error!("{message}");
                    // Re-assert the relief path with the main valve.
                    step.valves = RELIEF.to_vec();
                    step.valves.push((0, true));
                    if let Some(l) = &mut self.latch {
                        l.abort = AbortStage::PilotOpen {
                            until_ms: now + thresholds.pilot_ms,
                        };
                    }
                    step.status = Some(message.clone());
                    // Normally already sent at the relief stage; never wait
                    // for the main-valve window.
                    step.ab_abort = !latch.ab_abort_sent;
                    step.notification = Some(message);
                } else if !latch.relief_commanded {
                    let message = format!(
                        "Tank overpressure during launch: {psi:.0} psi >= {:.0}. No automatic valve action or Abort after T0.",
                        thresholds.abort_psi
                    );
                    log::error!("{message}");
                    if let Some(l) = &mut self.latch {
                        l.abort = AbortStage::Aborted;
                    }
                    step.alarms.insert(0, message);
                }
            }
            (Some(latch), _) if latch.abort == AbortStage::AbortOwed => {
                if let Some(l) = &mut self.latch {
                    l.abort = AbortStage::Aborted;
                }
                if burn {
                    // A Launch admitted meanwhile: no automatic Abort from then on.
                    log::error!(
                        "tank overpressure Abort not sent: Launch admitted while it was owed"
                    );
                } else {
                    step.abort = true;
                }
            }
            (Some(latch), _) => {
                if let AbortStage::PilotOpen { until_ms } = latch.abort
                    && now >= until_ms
                {
                    if let Some(l) = &mut self.latch {
                        l.abort = AbortStage::Aborted;
                    }
                    // Pilot closed first, then Abort, in that order.
                    step.valves = vec![(0, false)];
                    step.abort = true;
                }
            }
            (None, Level::Untrusted(psi)) => {
                let message = if burn {
                    format!(
                        "Tank pressure {psi:.0} psi >= {:.0} but the reading is untrusted (not yet stable, at 0 psi or below {:.0} psi since the start or the last sensor fault): not acted on. No automatic valve action after T0.",
                        thresholds.relief_psi,
                        TRUST_FLOOR_PSI.min(thresholds.relief_psi)
                    )
                } else {
                    // Only the harmless part: nothing can keep filling.
                    step.valves = vec![(4, false), (3, false)];
                    format!(
                        "Tank pressure {psi:.0} psi >= {:.0} but the reading is untrusted (not yet stable, at 0 psi or below {:.0} psi since the start or the last sensor fault): not acted on. Nitrous and Nitrogen closed; no relief, no Abort. Check the tank pressure transducer.",
                        thresholds.relief_psi,
                        TRUST_FLOOR_PSI.min(thresholds.relief_psi)
                    )
                };
                log::warn!("{message}");
                step.alarms.push(message);
            }
            (None, Level::Normal) => {}
        }
        step
    }
}

/// Evaluate the freshest valve-board pressure. Called on every valve-board
/// pressure receipt and every GSE tick. Never under the dispatch gate.
pub(crate) fn evaluate(state: &Arc<AppState>) {
    for done in act(state) {
        done.settle(state);
    }
}
/// The same, for a caller that must not wait for the GSE lock: everything is
/// decided and sent, and what is left to settle is handed to `unsettled`.
fn evaluate_without_waiting(state: &Arc<AppState>, mut unsettled: impl FnMut(Sent)) {
    let done = act(state);
    if done.is_empty() {
        return;
    }
    if let Some(router) = state.topology_router.get()
        && let Err(error) = crate::telemetry_task::dispatch_abort_tx(router)
    {
        log::error!("failed to flush overpressure commands: {error:?}");
    }
    done.into_iter().for_each(&mut unsettled);
}
/// Decide and send. Takes neither the GSE lock nor the dispatch gate, and
/// waits for no disk. While a Launch is being saved nothing is observed: the
/// same samples are judged again once its outcome is known.
fn act(state: &Arc<AppState>) -> Vec<Sent> {
    let protection = &state.gse.overpressure;
    let _turn = leaf(&protection.0.turn);
    let mut done = Vec::new();
    let mut decide = |sample: Option<Sample>, published: &Published| {
        let step = loop {
            let Some((burn, launches)) = burning(state) else {
                return false;
            };
            #[cfg(test)]
            automatic_abort::between::here(automatic_abort::between::Point::OverpressureDecided);
            let mut monitor = protection.lock();
            // A Launch is refused by a latched monitor, checked once it is
            // admitted: it is either admitted by now, or it sees the latch.
            if state.gse.abort.launches() != Some(launches) {
                continue;
            }
            let mut step = monitor.decide(sample, published.now(), &published.thresholds, burn);
            protection.note_trust(&monitor);
            owe(protection, &mut step);
            break step;
        };
        if !step.is_empty() {
            done.push(send(state, step));
        }
        true
    };
    // Each reading as it was received, in order. While the watch runs it is
    // the one source: the runtime's copy lags behind it (the telemetry worker
    // replays its backlog) and, under boot-clock stamps, would come back
    // looking fresh, resetting timers and raising false sensor faults.
    while let Some(sample) = protection.0.watch.next(state, &protection.published()) {
        if !decide(Some(sample), &protection.published()) {
            protection.0.watch.put_back(sample);
            return done;
        }
    }
    let published = protection.published();
    let sample = (!protection.0.watch.running())
        .then_some(published.sample)
        .flatten();
    // Time alone (the main-valve window, an owed Abort) without a reading.
    decide(sample, &published);
    done
}
/// Leaves the step's runtime part to the next holder of the GSE lock. Called
/// with the monitor held.
fn owe(protection: &Protection, step: &mut Step) {
    step.relief = step.retire.is_some();
    if step.retire.is_some() || step.status.is_some() {
        leaf(&protection.0.owed).push(Owed {
            retire: step.retire.take(),
            status: step.status.take(),
        });
    }
}
/// The main-valve reassertion of a contended relief (tests).
#[cfg(test)]
pub(crate) fn reassert_for_test(state: &Arc<AppState>) {
    reassert(state);
}
/// Decide and send, and leave the rest unsettled (tests).
#[cfg(test)]
pub(crate) fn act_for_test(state: &Arc<AppState>) -> usize {
    act(state).len()
}
/// Transmit one step, in the order relief, main valve, Actuator Board, Abort.
fn send(state: &Arc<AppState>, step: Step) -> Sent {
    let mut sent = Sent::default();
    // Work that holds the runtime may still apply what it decided before.
    sent.contended =
        step.relief && (state.gse.try_lock().is_err() || try_dispatch_gate().is_none());
    let router = state.topology_router.get();
    if !step.valves.is_empty() {
        match router {
            Some(router) => sent.failed = send_valves(state, router, &step.valves),
            None => sent.no_router = true,
        }
    }
    if step.ab_abort {
        sent.ab_abort = Some(send_ab_abort(state));
    }
    if step.abort {
        sent.abort = Some(send_abort(state));
    }
    sent.step = step;
    sent
}
/// The packets of the valve effects. An error ends them, after the best effort
/// closes of both supplies: never continue opening a supply after an error.
fn send_valves(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    valves: &[(usize, bool)],
) -> Option<String> {
    for &(index, open) in valves {
        let kind = crate::telemetry_schema::data_type(if index < 3 {
            "VALVE_COMMAND"
        } else {
            "ACTUATOR_COMMAND"
        });
        let payload = if open { OPEN[index] } else { CLOSE[index] };
        match queue_controller_with_stop_fence(state, router, kind, &[payload | 0x80]) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                log::error!("GSE command failed: {error}");
                for index in [4, 3] {
                    let _ = crate::telemetry_task::queue_automatic_controller_command(
                        router,
                        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                        CLOSE[index],
                    );
                }
                return Some(error.to_string());
            }
        }
        log::info!(
            "GSE overpressure command queued valve={} requested={} payload={payload:02x}",
            ["Pilot", "Vent", "Dump", "Nitrogen", "Nitrous"][index],
            if open { "open" } else { "closed" },
        );
        state.set_pending_umbilical_valve_state(KEYS[index], open);
    }
    None
}

/// What was sent, and what is still to be told to the runtime and the operator.
#[derive(Default)]
struct Sent {
    step: Step,
    contended: bool,
    failed: Option<String>,
    no_router: bool,
    ab_abort: Option<Result<bool, &'static str>>,
    abort: Option<AbortOutcome>,
}
enum AbortOutcome {
    Sent,
    NotAdmitted,
    NoRouter,
    /// Asked again with the next evaluation.
    Owed,
}
impl Sent {
    /// May wait for the GSE lock.
    fn settle(self, state: &Arc<AppState>) {
        #[cfg(test)]
        if watch::PANIC_NEXT_SETTLE.swap(false, std::sync::atomic::Ordering::AcqRel) {
            panic!("test: settlement fails");
        }
        let step = self.step;
        if self.contended {
            drop(dispatch_gate());
        }
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            if !step.valves.is_empty() || matches!(self.ab_abort, Some(Ok(true))) {
                rt.effects_queued = true;
            }
            if self.failed.is_some() || self.no_router {
                if !crate::runtime_mode::is_hitl() {
                    rt.operational.saved.qualification.latch(if self.no_router {
                        Fault::TopologyLost
                    } else {
                        Fault::MissingTelemetry
                    });
                    rt.operational.running = false;
                    if !self.no_router {
                        rt.operational.qd = QdWait::default();
                        rt.operational.qd_launch_admission = None;
                    }
                    let _ = rt.operational.persist();
                }
                if !self.no_router {
                    rt.fill_trim = None;
                }
                rt.engine.fault(
                    now,
                    if self.no_router {
                        "No hardware command router is available"
                    } else {
                        "Command transport failed"
                    },
                );
            }
        }
        if self.contended {
            reassert(state);
        }
        if self.no_router {
            state.add_notification("GSE sequence failed: no hardware command router is available");
        } else if self.failed.is_some() {
            state
                .add_notification("GSE command transport failed. Verify supply valves are closed.");
        } else if let Some(message) = step.notification {
            let persistent = state.gse.lock().unwrap().engine.status.phase == Phase::Fault
                || message.starts_with(gse_sequence::FAILURE_PAUSE_PREFIX);
            state.add_notification_with_persistence(message, persistent);
        }
        if let Some(Err(refused)) = self.ab_abort {
            let _ = state.add_notification_with_persistence(refused.to_string(), true);
        }
        for alarm in step.alarms {
            let _ = state.add_notification_with_persistence(alarm, true);
        }
        match self.abort {
            None | Some(AbortOutcome::Owed) => {}
            Some(AbortOutcome::Sent) => {
                crate::sequences::refresh_action_policy_now(state);
                state.broadcast_action_policy_snapshot();
            }
            Some(AbortOutcome::NoRouter) => {
                let _ = state.add_notification_with_persistence(
                    "Tank overpressure Abort could not be sent: no hardware command router"
                        .to_string(),
                    true,
                );
            }
            Some(AbortOutcome::NotAdmitted) => {
                let _ = state.add_notification_with_persistence(
                    "Tank overpressure Abort was not admitted (already aborted, Stop pending or launch admitted); dump and vent remain open".to_string(),
                    true,
                );
            }
        }
    }
}
/// The relief commands went out while other work held the runtime or the
/// dispatch gate, and that work may have queued what it had already decided
/// (a supply opening, a vent closing) after them. Automation is retired now:
/// command the relief once more.
fn reassert(state: &Arc<AppState>) {
    let protection = &state.gse.overpressure;
    let _turn = leaf(&protection.0.turn);
    let mut valves = RELIEF.to_vec();
    let now = protection.published().now();
    match protection
        .lock()
        .latch
        .as_ref()
        .filter(|latch| latch.relief_commanded)
        .map(|latch| latch.abort)
    {
        // Only inside its window: once it has passed the main valve is
        // closed for good, whatever comes later.
        Some(AbortStage::PilotOpen { until_ms }) if now < until_ms => valves.push((0, true)),
        Some(_) => {}
        None => return,
    }
    if burning(state).is_none_or(|(burn, _)| burn) {
        return;
    }
    if let Some(router) = state.topology_router.get() {
        let _ = send_valves(state, router, &valves);
        let _ = crate::telemetry_task::dispatch_abort_tx(router);
    }
}

/// Valve Board WARNING ingress. Returns the text to show the operator, or
/// None for a repeat of the same stage and trip. A board relief the station
/// has not latched itself (link was down, or a different configured
/// threshold) is adopted: station automation is retired so nothing re-opens
/// a supply or re-closes dump/vent, and the same relief outputs and the
/// Actuator Board overpressure abort are commanded (harmless duplicates of the
/// board's own; they also cover a lost Valve Board to Actuator Board command).
/// The board owns its main-valve window and Abort.
pub(crate) fn board_warning(state: &Arc<AppState>, text: &str) -> Option<String> {
    let Some((code, psi, trip)) = parse_board_report(text) else {
        return Some(text.to_string());
    };
    let display = text[..text.rfind(" [").unwrap_or(text.len())].to_string();
    let quiet_period_over = state
        .network_health
        .lock()
        .unwrap()
        .connected_for(crate::types::Board::ValveBoard.sender_id(), std::time::Instant::now())
        .is_some_and(|connected| connected >= SENSOR_STALE_RECONNECT_GRACE)
        // While it applies a recover or resync the board drives its outputs
        // safe and can miss samples; that gap is not a sensor fault.
        && !state
            .board_recovery
            .apply_requested_within(crate::types::Board::ValveBoard, SENSOR_STALE_RECOVERY_GRACE);
    // Tank pressure source choice for the fire record (htfp_live): a
    // lock-free note, display and record only, before any protection lock.
    if "FSI".contains(code) && (code != 'S' || quiet_period_over) {
        crate::htfp_live::tank_source::note_board_fault(code);
    }
    let protection = &state.gse.overpressure;
    let sent = {
        // The board acts by itself: adopting its report waits for a Launch
        // that is being saved.
        let (burn, _turn, mut monitor) = loop {
            let decided = burning(state).and_then(|(burn, launches)| {
                let turn = leaf(&protection.0.turn);
                let monitor = protection.lock();
                (state.gse.abort.launches() == Some(launches)).then_some((burn, turn, monitor))
            });
            match decided {
                Some(decided) => break decided,
                None => crate::unpin::blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }),
            }
        };
        let published = protection.published();
        let now = published.now();
        let changed = monitor
            .board
            .as_ref()
            .is_none_or(|b| b.code != code || b.trip != trip);
        match code {
            'C' => monitor.board = None,
            'F' | 'S' | 'I' | 'U' => {
                // A sensor fault is reported, never adopted as a trip, and the
                // station no longer trusts the series either.
                monitor.lose_trust(match code {
                    'F' => UntrustCause::Invalid,
                    'S' => UntrustCause::Stale,
                    'I' => UntrustCause::Floating,
                    _ => UntrustCause::ValveBoardUntrusted,
                });
                if code == 'S' {
                    monitor.startup_seen = false;
                }
                protection.note_trust(&monitor);
                let repeat = monitor.board_sensor.as_ref().is_some_and(|b| {
                    b.code == code && now.saturating_sub(b.at_ms) < SENSOR_FAULT_SHOW_MS
                });
                monitor.board_sensor = Some(BoardReport {
                    code,
                    psi,
                    trip,
                    at_ms: now,
                });
                if code == 'S' && !quiet_period_over {
                    return None;
                }
                return (!repeat).then(|| match code {
                    'I' => format!(
                        "{display}. Tank pressure sensor implausible or not connected (reading {psi} psi); not an overpressure."
                    ),
                    'U' => format!(
                        "{display}. The Valve Board closed Nitrogen and Nitrous only: it does not trust the reading yet. Check the tank pressure transducer."
                    ),
                    _ => display,
                });
            }
            _ => {
                monitor.board = Some(BoardReport {
                    code,
                    psi,
                    trip,
                    at_ms: now,
                })
            }
        }
        let settling = monitor
            .board_ack_at
            .is_some_and(|at| now.saturating_sub(at) < BOARD_ACK_SETTLE_MS);
        let adopt = code != 'C' && monitor.latch.is_none() && (changed || !settling);
        if !adopt {
            return changed.then_some(display);
        }
        let relief_psi = published.thresholds.relief_psi;
        let alarm = code == 'L' || burn;
        monitor.latch = Some(Latch {
            peak_psi: psi as f32,
            threshold_psi: relief_psi,
            at_ms: now,
            message: display.clone(),
            relief_commanded: !alarm,
            abort: if alarm || code == 'R' {
                AbortStage::NotRequired
            } else {
                AbortStage::Aborted
            },
            ab_abort_sent: false,
        });
        if alarm {
            drop(monitor);
            Sent {
                step: Step {
                    alarms: vec![display],
                    ..Default::default()
                },
                ..Default::default()
            }
        } else {
            log::error!("{display}; adopting the Valve Board overpressure latch");
            let notice = format!(
                "{display}. Supplies closed, dump and vent open by the Valve Board. Acknowledge after pressure drops."
            );
            let mut step = Step {
                retire: Some(display),
                status: Some(notice.clone()),
                valves: RELIEF.to_vec(),
                ab_abort: true,
                notification: Some(notice),
                ..Default::default()
            };
            owe(protection, &mut step);
            drop(monitor);
            send(state, step)
        }
    };
    sent.settle(state);
    None
}

/// Queue the Actuator Board overpressure abort through the same controller
/// fence as the automatic supply closes. It is an abort-safe direction (all
/// AB outputs off), so a pending Stop never holds it back. Recorded on the
/// latch only once queued, so a later abort stage retries a failed send.
// Safety catalog (About safety): overpressure-relief, overpressure-abort. Keep backend/src/safety_catalog_rules.rs in step.
fn send_ab_abort(state: &Arc<AppState>) -> Result<bool, &'static str> {
    let Some(router) = state.topology_router.get() else {
        return Err(
            "Tank overpressure: Actuator Board abort could not be sent: no hardware command router",
        );
    };
    let queued = queue_controller_with_stop_fence(
        state,
        router,
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        &[AB_ABORT_PAYLOAD],
    );
    match queued {
        Ok(true) => {
            log::warn!(
                "tank overpressure: Actuator Board abort queued payload={AB_ABORT_PAYLOAD:02x}"
            );
            if let Some(latch) = &mut state.gse.overpressure.lock().latch {
                latch.ab_abort_sent = true;
            }
            Ok(true)
        }
        Ok(false) => {
            log::error!("tank overpressure: Actuator Board abort not admitted");
            Ok(false)
        }
        Err(error) => {
            log::error!("tank overpressure: Actuator Board abort failed: {error:?}");
            Err("Tank overpressure: Actuator Board abort could not be sent")
        }
    }
}

/// Same dispatch as the safety task's automatic abort, in every mode.
fn send_abort(state: &Arc<AppState>) -> AbortOutcome {
    let Some(router) = state.topology_router.get() else {
        return AbortOutcome::NoRouter;
    };
    match decide_automatic_abort(state, automatic_generation(state)) {
        automatic_abort::Decision::Claimed(claim) => {
            if let Err(error) = send_automatic_abort(
                state,
                router,
                &claim,
                "Tank overpressure abort",
                crate::abort_retirement::AbortCause::Overpressure,
            ) {
                log::error!("failed to queue overpressure abort: {error:?}");
            }
            AbortOutcome::Sent
        }
        automatic_abort::Decision::LaunchSaving | automatic_abort::Decision::Busy => {
            // Owed: asked again at the next evaluation, once the Launch, the
            // record or the Clear is done. The main valve stays closed.
            if let Some(latch) = &mut state.gse.overpressure.lock().latch {
                latch.abort = AbortStage::AbortOwed;
            }
            AbortOutcome::Owed
        }
        automatic_abort::Decision::Startup(_) | automatic_abort::Decision::Unavailable => {
            log::error!(
                "tank overpressure abort not admitted (already aborted, Stop pending or launch admitted)"
            );
            AbortOutcome::NotAdmitted
        }
    }
}

/// While the latch owns the valves, only relief-direction controls remain.
pub(crate) fn command_allowed(rt: &Runtime, cmd: &TelemetryCommand) -> Option<bool> {
    // The board latch refuses these itself; the station never fights it.
    if !rt.overpressure.owns_valves() && !rt.overpressure.board_owns(rt.now()) {
        return None;
    }
    let open = |i: usize| rt.valves[i].is_some_and(|v| v.open);
    Some(match cmd {
        TelemetryCommand::Abort
        | TelemetryCommand::NitrogenClose
        | TelemetryCommand::NitrousClose => true,
        TelemetryCommand::Dump => !open(2),
        TelemetryCommand::NormallyOpen => !open(1),
        TelemetryCommand::Pilot => open(0),
        TelemetryCommand::Nitrogen => open(3),
        TelemetryCommand::Nitrous => open(4),
        _ if valve_command(cmd) => false,
        TelemetryCommand::Turbocharge | TelemetryCommand::Launch => false,
        _ if action(cmd).is_some() => false,
        _ => {
            return matches!(
                crate::sequences::command_name(cmd),
                "GroundStationLaunch"
                    | "IgniterSequence"
                    | "RetractPlumbing"
                    | "Igniter"
                    | "Postinit"
            )
            .then_some(false);
        }
    })
}

/// Explicit operator acknowledgement once a fresh reading is below relief.
// Safety catalog (About safety): overpressure-latch. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn acknowledge(state: &AppState) -> Result<(), String> {
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    let protection = rt.overpressure.clone();
    let mut monitor = protection.lock();
    let board = monitor.board.clone();
    let latch = match (monitor.latch.clone(), &board) {
        (Some(latch), _) => latch,
        (None, Some(b)) => Latch {
            peak_psi: b.psi as f32,
            threshold_psi: 0.0,
            at_ms: b.at_ms,
            message: String::new(),
            relief_commanded: false,
            abort: AbortStage::NotRequired,
            ab_abort_sent: false,
        },
        (None, None) => return Err("No tank overpressure error is latched".into()),
    };
    if latch.abort == AbortStage::AbortOwed {
        return Err("The overpressure Abort is still waiting to be sent".into());
    }
    if matches!(latch.abort, AbortStage::PilotOpen { .. })
        || board
            .as_ref()
            .is_some_and(|b| b.code == 'P' && now.saturating_sub(b.at_ms) <= BOARD_FRESH_MS)
    {
        return Err("Main-valve overpressure relief is still running".into());
    }
    let thresholds = Thresholds::from_config(&rt.engine.config);
    if monitor.settling() {
        return Err(
            "Tank pressure sensor implausible or not connected: wait for a settled reading to acknowledge".into(),
        );
    }
    match fresh(rt.valve_pressure, now) {
        Some(p) if p.value < thresholds.relief_psi => {}
        Some(p) => {
            return Err(format!(
                "Tank pressure {:.0} psi is still at or above {:.0} psi",
                p.value, thresholds.relief_psi
            ));
        }
        None => return Err("A fresh valve-board tank pressure is required to acknowledge".into()),
    }
    monitor.latch = None;
    monitor.relief_since = None;
    monitor.abort_since = None;
    rt.engine.status.message = format!(
        "Tank overpressure acknowledged (peak {:.0} psi); valves unchanged, manual control",
        latch.peak_psi
    );
    if board.is_none() {
        return Ok(());
    }
    // The board validates its own fresh pressure; while it stays latched it
    // keeps re-announcing and the station adopts it again.
    monitor.board_ack_at = Some(now);
    drop(monitor);
    drop(rt);
    let Some(router) = state.topology_router.get() else {
        return Err(
            "Valve Board overpressure acknowledgement not sent: no hardware command router".into(),
        );
    };
    crate::telemetry_task::queue_controller_command(
        router,
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[BOARD_ACK_COMMAND],
    )
    .map_err(|error| format!("Valve Board overpressure acknowledgement not sent: {error:?}"))
}

/// `vb_connected`: the Valve Board is on the network now. Its stale-sensor
/// report is hidden while it is offline; the board-offline alert covers that.
pub(super) fn decorate_status(rt: &Runtime, vb_connected: bool, response: &mut serde_json::Value) {
    let monitor = rt.overpressure.lock().clone();
    response["overpressure_latched"] = serde_json::json!(monitor.latched());
    // Whether automatic protection may act on the Valve Board tank PT, and
    // why not: for the operator and the tank-source selection.
    response["ox_tank_pt_trusted"] = serde_json::json!(monitor.trusted);
    response["ox_tank_pt_untrusted_reason"] =
        serde_json::json!(monitor.untrusted_reason().map(UntrustCause::as_str));
    response["overpressure"] =
        monitor
            .latch
            .as_ref()
            .map_or(serde_json::json!({"latched": false}), |l| {
                serde_json::json!({
                    "latched": true,
                    "message": l.message,
                    "peak_psi": l.peak_psi,
                    "threshold_psi": l.threshold_psi,
                    "relief_commanded": l.relief_commanded,
                    "abort": format!("{:?}", l.abort),
                    "at_ms": l.at_ms,
                })
            });
    response["overpressure"]["valve_board"] =
        monitor.board.as_ref().map_or(serde_json::Value::Null, |b| {
            serde_json::json!({
                "stage": b.code.to_string(),
                "psi": b.psi,
                "trip": b.trip,
                "holds_relief": monitor.board_owns(rt.now()),
            })
        });
    response["overpressure"]["sensor"] = sensor_status(&monitor, rt.now(), vb_connected);
}

/// Tank pressure sensor health for the operator: an implausible step on the
/// station's own check, or a Valve Board sensor fault report. Never a trip.
fn sensor_status(monitor: &Monitor, now: u64, vb_connected: bool) -> serde_json::Value {
    let station = monitor.sensor_fault_recent(now);
    let board = monitor
        .board_sensor
        .as_ref()
        .filter(|b| now.saturating_sub(b.at_ms) <= SENSOR_FAULT_SHOW_MS)
        .filter(|b| vb_connected || b.code != 'S');
    let message = match (station, board) {
        (Some(fault), _) => Some(sensor_fault_message(fault)),
        (None, Some(b)) => Some(match b.code {
            'I' => format!(
                "Valve Board: tank pressure sensor implausible or not connected (reading {} psi); not an overpressure.",
                b.psi
            ),
            'F' => format!(
                "Valve Board: tank pressure sensor invalid (raw ADC {}); not an overpressure.",
                b.psi
            ),
            'U' => format!(
                "Valve Board: tank pressure reading {} psi untrusted, not acted on (Nitrogen and Nitrous closed only).",
                b.psi
            ),
            _ => "Valve Board: tank pressure sensor stale; overpressure protection has no reading."
                .to_string(),
        }),
        (None, None) => None,
    };
    serde_json::json!({
        "fault": message.is_some(),
        "implausible": station.is_some() || board.is_some_and(|b| b.code == 'I'),
        "settling": monitor.settling(),
        "trusted": monitor.trusted,
        "message": message,
        "station": station.map(|f| serde_json::json!({
            "from_psi": f.from_psi,
            "to_psi": f.to_psi,
            "step_ms": f.step_ms,
            "at_ms": f.at_ms,
            "count": f.count,
            "first_at_ms": f.first_at_ms,
        })),
        "valve_board": board.map(|b| serde_json::json!({
            "code": b.code.to_string(),
            "value": b.psi,
            "at_ms": b.at_ms,
        })),
    })
}

pub(super) async fn acknowledge_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if !principal.allows_command_name("CancelFill") {
        return StatusCode::FORBIDDEN.into_response();
    }
    match acknowledge(&state) {
        Ok(()) => {
            crate::sequences::refresh_action_policy_now(&state);
            Json(serde_json::json!({"acknowledged": true})).into_response()
        }
        Err(error) => (StatusCode::CONFLICT, error).into_response(),
    }
}
