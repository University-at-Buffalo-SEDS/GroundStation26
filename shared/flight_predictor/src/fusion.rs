//! The in-flight altitude: the rocket's barometer and GPS together
//! (docs/flight-predictor.md, "Barometer and GPS").
//!
//! The barometer gives a smooth short-term altitude and vertical rate; GPS
//! gives the absolute altitude. [`StateEstimator`] runs an alpha-beta filter
//! on the barometric altitude (the FC's altitude above its ground reference,
//! put on MSL by the site altitude plus a bias) and pulls the bias slowly to
//! GPS while both are good, so a GPS altitude dropout leaves the barometer
//! (with the last bias) in charge and a barometer that is rejected leaves the
//! filter coasting on GPS. Barometer samples are rejected:
//!
//! - transonic and above (Mach ≥ 0.8 from the estimator's own velocity): the
//!   static port reads the shock, not the air;
//! - within [`EJECTION_WINDOW_MS`] of a deployment and near apogee on the way
//!   up (an ejection charge pressurises the bay);
//! - as a spike: a jump the filter's state cannot explain.
//!
//! The transonic and near-apogee gates use the filter's own velocity, which
//! only the rejected samples could correct; so the apogee wait never applies
//! during the burn, and either gate lasting [`GATE_LOCKOUT_MS`] with no
//! current GPS altitude restarts the filter on the barometer rather than
//! freezing it.
//!
//! The two disagreeing by more than the tolerance is flagged, never hidden.
//! [`StateEstimator::pressure_input`] passes a barometer pressure on to the
//! weather profile only when it is trustworthy: subsonic below Mach 0.8, not
//! during the burn, away from a deployment, and agreeing with GPS altitude.
//! The rocket's temperature is never used (the tube is not ventilated).
use crate::flight::atmosphere;
use crate::geo::{Origin, round};
use crate::inflight::{Phase, Sample, StateSigma};
use serde::{Deserialize, Serialize};

/// Barometer samples this close to a deployment are rejected (ms after it).
pub const EJECTION_WINDOW_MS: i64 = 3_000;
/// The transonic band starts here (and the barometer is not used above it).
pub const MACH_TRANSONIC: f64 = 0.8;
/// The spike gate's fixed part (m); it grows by 60 m/s times the gap.
pub const SPIKE_GATE_M: f64 = 10.0;
/// A transonic or apogee-wait rejection this long with no current GPS
/// altitude restarts the filter on the barometer (ms): the estimate froze,
/// not the air.
pub const GATE_LOCKOUT_MS: i64 = 2_000;
/// A GPS altitude older than this is a dropout (ms).
pub const GPS_STALE_MS: i64 = 3_000;
/// The barometer counts as current this long after its last good sample (ms).
pub const BARO_STALE_MS: i64 = 1_500;
/// Disagreement tolerance (m): the larger of this and 3σ of the GPS altitude.
pub const DISAGREE_M: f64 = 40.0;
/// Time constant (s) of the bias pulling the barometer onto GPS.
pub const BIAS_TAU_S: f64 = 10.0;
/// Near apogee on the way up (|vertical rate| below this, m/s) the barometer waits.
pub const APOGEE_VU: f64 = 15.0;
/// Liftoff: the vertical rate first above this (m/s).
pub const LIFTOFF_VU: f64 = 15.0;

/// One rocket GPS fix. Velocity and accuracies are optional: a receiver that
/// reports them (a GNSS navigation solution) gives them; plain fixes are
/// differenced.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpsFix {
    pub t_ms: i64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    /// None (or not finite): no altitude in this fix.
    pub alt_msl_m: Option<f64>,
    /// East, north, up (m/s), when the receiver reports it.
    #[serde(default)]
    pub vel_enu_mps: Option<[f64; 3]>,
    #[serde(default)]
    pub h_acc_m: Option<f64>,
    #[serde(default)]
    pub v_acc_m: Option<f64>,
}

/// One barometer sample: the FC's altitude above its ground reference and
/// the static pressure (the sensor temperature is never used).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaroSample {
    pub t_ms: i64,
    pub alt_agl_m: Option<f64>,
    pub pressure_pa: Option<f64>,
}

/// Why a barometer sample was not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaroReject {
    Transonic,
    Burn,
    Ejection,
    Spike,
    /// Pressure input only: GPS altitude disagrees (or is missing).
    Disagrees,
    NoGpsAltitude,
    Invalid,
}

impl BaroReject {
    pub fn text(self) -> &'static str {
        match self {
            Self::Transonic => "transonic or faster (Mach ≥ 0.8)",
            Self::Burn => "motor burning",
            Self::Ejection => "around a deployment",
            Self::Spike => "spike",
            Self::Disagrees => "disagrees with GPS altitude",
            Self::NoGpsAltitude => "no GPS altitude to check against",
            Self::Invalid => "no valid reading",
        }
    }
}

/// The atmosphere the estimator converts with (the prediction's environment).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FusionConfig {
    pub site_msl_m: f64,
    pub temp_offset_k: f64,
    pub p_sl_pa: f64,
    /// The motor's burn time (s): the barometer waits this long after liftoff.
    pub burn_s: f64,
}

/// The altitude as the Simulator page shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Altitude {
    pub t_ms: i64,
    pub fused_msl_m: Option<f64>,
    pub vu_mps: Option<f64>,
    pub gps_msl_m: Option<f64>,
    pub gps_age_s: Option<f64>,
    /// The barometer's altitude on MSL (site + FC altitude + bias).
    pub baro_msl_m: Option<f64>,
    pub baro_age_s: Option<f64>,
    pub bias_m: f64,
    pub mach: Option<f64>,
    /// The last barometer sample's rejection, in words (None: used).
    pub baro_rejected: Option<String>,
    pub disagree: bool,
    pub gps_altitude_dropout: bool,
}

/// The barometer pressure the weather profile may use (gated).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PressureAt {
    pub t_ms: i64,
    pub h_agl_m: f64,
    pub pressure_pa: f64,
}

#[derive(Clone, Debug)]
pub struct StateEstimator {
    cfg: FusionConfig,
    origin: Option<Origin>,
    /// Filter state: altitude MSL (m), vertical rate (m/s), at t_ms.
    h: Option<(f64, f64, i64)>,
    bias: Option<f64>,
    last_gps: Option<GpsFix>,
    prev_gps: Vec<GpsFix>,
    last_gps_alt: Option<(f64, i64, Option<f64>)>,
    last_baro: Option<(f64, i64)>,
    last_baro_ok_ms: Option<i64>,
    last_pressure: Option<(f64, i64)>,
    last_reject: Option<BaroReject>,
    spike_since: Option<i64>,
    /// Since when the barometer has been rejected (continuously) by a gate
    /// on the filter's own velocity (transonic, apogee wait).
    gate_since: Option<i64>,
    /// The apogee wait lapsed once (no GPS to end it): not used again.
    apogee_wait_lapsed: bool,
    liftoff_ms: Option<i64>,
    event_ms: Option<i64>,
    phase: Phase,
    /// The highest filtered altitude (m MSL) since liftoff.
    highest: Option<f64>,
}

fn finite(x: Option<f64>) -> Option<f64> {
    x.filter(|v| v.is_finite())
}

impl StateEstimator {
    pub fn new(cfg: FusionConfig) -> Self {
        Self {
            cfg,
            origin: None,
            h: None,
            bias: None,
            last_gps: None,
            prev_gps: Vec::new(),
            last_gps_alt: None,
            last_baro: None,
            last_baro_ok_ms: None,
            last_pressure: None,
            last_reject: None,
            spike_since: None,
            gate_since: None,
            apogee_wait_lapsed: false,
            liftoff_ms: None,
            event_ms: None,
            phase: Phase::Ascent,
            highest: None,
        }
    }

    /// The phase from the FC; a change to drogue or main is a deployment.
    pub fn set_phase(&mut self, phase: Phase, t_ms: i64) {
        if phase != self.phase && matches!(phase, Phase::Drogue | Phase::Main) {
            self.event_ms = Some(t_ms);
        }
        self.phase = phase;
    }

    /// A deployment (or apogee) event at `t_ms`.
    pub fn event(&mut self, t_ms: i64) {
        self.event_ms = Some(t_ms);
    }

    fn predict(&self, t_ms: i64) -> Option<(f64, f64)> {
        self.h
            .map(|(h, v, t)| (h + v * ((t_ms - t) as f64 / 1000.0), v))
    }

    fn update(&mut self, z: f64, t_ms: i64, alpha: f64, beta: f64) {
        match self.h {
            None => self.h = Some((z, 0.0, t_ms)),
            Some((h, v, t)) => {
                let dt = ((t_ms - t) as f64 / 1000.0).max(0.0);
                if dt <= 0.0 {
                    self.h = Some((h + alpha * (z - h), v, t));
                    return;
                }
                let hp = h + v * dt;
                let r = z - hp;
                self.h = Some((hp + alpha * r, v + beta * r / dt, t_ms));
            }
        }
        if let Some((_, v, _)) = self.h
            && self.liftoff_ms.is_none()
            && v > LIFTOFF_VU
        {
            self.liftoff_ms = Some(t_ms);
        }
        if let Some((h, _, _)) = self.h
            && self.liftoff_ms.is_some()
        {
            self.highest = Some(self.highest.map_or(h, |m: f64| m.max(h)));
        }
    }

    /// The horizontal velocity (east, north) from the newest fixes: the
    /// receiver's own when present, else differenced over 1–4 s.
    fn horizontal(&self) -> Option<(f64, f64)> {
        let last = self.last_gps?;
        if let Some(v) = last.vel_enu_mps {
            return Some((v[0], v[1]));
        }
        let prev = self
            .prev_gps
            .iter()
            .rev()
            .find(|f| last.t_ms - f.t_ms >= 1000 && last.t_ms - f.t_ms <= 4000)?;
        let dt = (last.t_ms - prev.t_ms) as f64 / 1000.0;
        let o = Origin {
            lat_deg: prev.lat_deg,
            lon_deg: prev.lon_deg,
            alt_msl_m: 0.0,
        };
        let (e, n) = o.en(last.lat_deg, last.lon_deg);
        Some((e / dt, n / dt))
    }

    /// The horizontal velocity (east, north m/s) when the fixes give one
    /// (the receiver's, or two fixes 1–4 s apart).
    pub fn horizontal_velocity(&self) -> Option<(f64, f64)> {
        self.horizontal()
    }

    /// Mach from the estimator's velocity at its altitude.
    pub fn mach(&self) -> Option<f64> {
        let (h, v, _) = self.h?;
        let (e, n) = self.horizontal().unwrap_or((0.0, 0.0));
        let a = atmosphere(h, self.cfg.temp_offset_k, self.cfg.p_sl_pa).3;
        Some((e * e + n * n + v * v).sqrt() / a)
    }

    fn burning(&self, t_ms: i64) -> bool {
        self.phase == Phase::Ascent
            && self
                .liftoff_ms
                .is_some_and(|l| ((t_ms - l) as f64 / 1000.0) < self.cfg.burn_s + 0.5)
    }

    fn near_event(&self, t_ms: i64) -> bool {
        let after = self
            .event_ms
            .is_some_and(|e| t_ms >= e && t_ms - e < EJECTION_WINDOW_MS);
        after || self.apogee_wait(t_ms)
    }

    /// Near apogee on the way up: never while the motor burns (a slow
    /// vertical rate there is a filter kicked by a noisy sample, not an
    /// apogee) and not again once the wait has lapsed without GPS.
    fn apogee_wait(&self, t_ms: i64) -> bool {
        self.phase == Phase::Ascent
            && self.liftoff_ms.is_some()
            && !self.burning(t_ms)
            && !self.apogee_wait_lapsed
            && self.h.is_some_and(|(_, v, _)| v.abs() < APOGEE_VU)
    }

    /// One GPS fix.
    pub fn gps(&mut self, fix: &GpsFix) {
        if self.last_gps.is_some_and(|g| fix.t_ms <= g.t_ms) {
            return;
        }
        if self.origin.is_none() {
            self.origin = Some(Origin {
                lat_deg: fix.lat_deg,
                lon_deg: fix.lon_deg,
                alt_msl_m: self.cfg.site_msl_m,
            });
        }
        if let Some(prev) = self.last_gps {
            self.prev_gps.push(prev);
            if self.prev_gps.len() > 16 {
                self.prev_gps.remove(0);
            }
        }
        self.last_gps = Some(*fix);
        let Some(alt) = finite(fix.alt_msl_m) else {
            return;
        };
        self.last_gps_alt = Some((alt, fix.t_ms, finite(fix.v_acc_m)));
        let baro_current = self
            .last_baro_ok_ms
            .is_some_and(|t| (fix.t_ms - t).abs() <= BARO_STALE_MS);
        match (self.last_baro, baro_current) {
            (Some((raw, _)), true) => {
                // Pull the bias toward GPS (initialised at once).
                let target = alt - raw;
                let tolerance = self.tolerance();
                let bias = match self.bias {
                    None => target,
                    // A GPS altitude this far off is a disagreement (flagged),
                    // not a bias to follow.
                    Some(b) if (target - b).abs() > tolerance => b,
                    Some(b) => {
                        let dt = self
                            .prev_gps
                            .last()
                            .map(|p| ((fix.t_ms - p.t_ms) as f64 / 1000.0).clamp(0.0, 5.0))
                            .unwrap_or(1.0);
                        b + (target - b) * (dt / BIAS_TAU_S).min(1.0)
                    }
                };
                self.bias = Some(bias);
            }
            _ => {
                // No usable barometer: the filter follows GPS.
                let (alpha, beta) = match fix.vel_enu_mps {
                    Some(_) => (0.6, 0.3),
                    None => (0.5, 0.2),
                };
                self.update(alt, fix.t_ms, alpha, beta);
                if let Some(v) = fix.vel_enu_mps
                    && let Some((h, _, t)) = self.h
                {
                    self.h = Some((h, v[2], t));
                }
            }
        }
    }

    /// One barometer sample; returns why it was rejected (None: used).
    pub fn baro(&mut self, s: &BaroSample) -> Option<BaroReject> {
        if let Some(p) = finite(s.pressure_pa).filter(|p| (1_000.0..=120_000.0).contains(p)) {
            self.last_pressure = Some((p, s.t_ms));
        } else {
            self.last_pressure = None;
        }
        let Some(agl) = finite(s.alt_agl_m) else {
            self.last_reject = Some(BaroReject::Invalid);
            return self.last_reject;
        };
        let raw = self.cfg.site_msl_m + agl;
        self.last_baro = Some((raw, s.t_ms));
        if self.bias.is_none()
            && let Some((g, gt, _)) = self.last_gps_alt
            && (s.t_ms - gt).abs() <= GPS_STALE_MS
        {
            // The first barometer sample with a current GPS altitude sets the bias.
            self.bias = Some(g - raw);
        }
        let transonic = self.mach().is_some_and(|m| m >= MACH_TRANSONIC);
        let apogee_wait = self.apogee_wait(s.t_ms);
        let after_event = self
            .event_ms
            .is_some_and(|e| s.t_ms >= e && s.t_ms - e < EJECTION_WINDOW_MS);
        if !(transonic || apogee_wait) {
            self.gate_since = None;
        }
        // Mach and the apogee wait come from the filter's own velocity, which
        // a rejected barometer no longer corrects: with no current GPS
        // altitude either, such a rejection lasting GATE_LOCKOUT_MS means the
        // estimate is what is wrong (a noisy sample kicked its velocity), and
        // the filter restarts on the barometer instead of freezing.
        let gps_current = self
            .last_gps_alt
            .is_some_and(|(_, t, _)| (s.t_ms - t).abs() <= GPS_STALE_MS);
        let stuck = (transonic || apogee_wait)
            && !gps_current
            && self
                .gate_since
                .is_some_and(|t| s.t_ms - t > GATE_LOCKOUT_MS);
        if stuck {
            self.h = None;
            self.gate_since = None;
            self.apogee_wait_lapsed |= apogee_wait;
        }
        let reject = if transonic && !stuck {
            self.gate_since.get_or_insert(s.t_ms);
            Some(BaroReject::Transonic)
        } else if apogee_wait && !stuck {
            self.gate_since.get_or_insert(s.t_ms);
            Some(BaroReject::Ejection)
        } else if after_event {
            Some(BaroReject::Ejection)
        } else {
            let z = raw + self.bias.unwrap_or(0.0);
            match self.predict(s.t_ms) {
                Some((hp, _)) => {
                    let dt = self
                        .h
                        .map(|(_, _, t)| ((s.t_ms - t) as f64 / 1000.0).abs())
                        .unwrap_or(0.0);
                    // 10 m plus what 60 m/s of unexplained rate could add:
                    // well above sensor noise, but below the single-sample
                    // outliers that would kick the rate at 50 Hz.
                    let gate = SPIKE_GATE_M + 60.0 * dt;
                    let spike = (z - hp).abs() > gate;
                    let lockout = spike && self.spike_since.is_some_and(|t| s.t_ms - t > 2_000);
                    if spike && !lockout {
                        self.spike_since.get_or_insert(s.t_ms);
                        Some(BaroReject::Spike)
                    } else {
                        if lockout {
                            // Persistently off: the barometer was right, restart on it.
                            self.h = None;
                        }
                        self.spike_since = None;
                        None
                    }
                }
                None => None,
            }
        };
        if reject.is_none() {
            let z = raw + self.bias.unwrap_or(0.0);
            self.update(z, s.t_ms, 0.4, 0.1);
            self.last_baro_ok_ms = Some(s.t_ms);
        }
        self.last_reject = reject;
        reject
    }

    fn tolerance(&self) -> f64 {
        let v = self.last_gps_alt.and_then(|g| g.2).unwrap_or(0.0);
        DISAGREE_M.max(3.0 * v)
    }

    /// The altitude now (`now_ms` ages the inputs).
    pub fn altitude(&self, now_ms: i64) -> Altitude {
        let gps = self.last_gps_alt;
        let baro_msl = self
            .last_baro
            .map(|(raw, _)| raw + self.bias.unwrap_or(0.0));
        let disagree = match (gps, self.last_baro) {
            (Some((g, gt, _)), Some((raw, bt))) => {
                (gt - bt).abs() <= GPS_STALE_MS
                    && (g - (raw + self.bias.unwrap_or(0.0))).abs() > self.tolerance()
                    || self.bias.is_some_and(|b| b.abs() > 3.0 * self.tolerance())
            }
            _ => false,
        };
        let state = self.predict(now_ms).or(self.h.map(|(h, v, _)| (h, v)));
        Altitude {
            t_ms: now_ms,
            fused_msl_m: state.map(|s| round(s.0, 1)),
            vu_mps: state.map(|s| round(s.1, 1)),
            gps_msl_m: gps.map(|g| round(g.0, 1)),
            gps_age_s: gps.map(|g| round((now_ms - g.1).max(0) as f64 / 1000.0, 1)),
            baro_msl_m: baro_msl.map(|b| round(b, 1)),
            baro_age_s: self
                .last_baro
                .map(|b| round((now_ms - b.1).max(0) as f64 / 1000.0, 1)),
            bias_m: round(self.bias.unwrap_or(0.0), 1),
            mach: self.mach().map(|m| round(m, 2)),
            baro_rejected: self.last_reject.map(|r| r.text().to_string()),
            disagree,
            gps_altitude_dropout: self.last_gps.is_some()
                && gps.is_none_or(|g| now_ms - g.1 > GPS_STALE_MS),
        }
    }

    /// The barometer pressure the weather profile may use now, or why not:
    /// the newest sample was used by the filter, subsonic (Mach < 0.8), not
    /// in the burn, away from a deployment, and the barometer altitude agrees
    /// with a current GPS altitude within the tolerance.
    pub fn pressure_input(&self, now_ms: i64) -> Result<PressureAt, BaroReject> {
        let (p, pt) = self.last_pressure.ok_or(BaroReject::Invalid)?;
        if now_ms - pt > BARO_STALE_MS {
            return Err(BaroReject::Invalid);
        }
        if let Some(r) = self.last_reject {
            return Err(r);
        }
        if self.mach().is_some_and(|m| m >= MACH_TRANSONIC) {
            return Err(BaroReject::Transonic);
        }
        if self.burning(pt) {
            return Err(BaroReject::Burn);
        }
        if self.near_event(pt) {
            return Err(BaroReject::Ejection);
        }
        let (g, gt, _) = self.last_gps_alt.ok_or(BaroReject::NoGpsAltitude)?;
        if (pt - gt).abs() > GPS_STALE_MS {
            return Err(BaroReject::NoGpsAltitude);
        }
        let (raw, _) = self.last_baro.ok_or(BaroReject::Invalid)?;
        if (raw - g).abs() > self.tolerance() {
            return Err(BaroReject::Disagrees);
        }
        Ok(PressureAt {
            t_ms: pt,
            h_agl_m: round(g - self.cfg.site_msl_m, 1),
            pressure_pa: p,
        })
    }

    /// Liftoff as the filter saw it: the vertical rate first above
    /// [`LIFTOFF_VU`] (station clock ms).
    pub fn liftoff_ms(&self) -> Option<i64> {
        self.liftoff_ms
    }

    /// The highest filtered altitude since liftoff (m MSL).
    pub fn highest_msl_m(&self) -> Option<f64> {
        self.highest
    }

    /// 1σ of the state [`Self::latest`] gives (the live apogee band's state
    /// inputs): the barometer in use (fused), else GPS with the receiver's
    /// velocity, else GPS differenced; a disagreement or a dropout widens it.
    pub fn state_sigma(&self, now_ms: i64) -> StateSigma {
        let baro = self.last_reject.is_none()
            && self
                .last_baro_ok_ms
                .is_some_and(|t| now_ms - t <= BARO_STALE_MS);
        let v_acc = self.last_gps_alt.and_then(|g| g.2).unwrap_or(0.0);
        let gps_vel = self.last_gps.is_some_and(|g| g.vel_enu_mps.is_some());
        let (mut alt, mut vu, source) = if baro {
            (4.0, 3.0, "barometer and GPS (fused)")
        } else if gps_vel {
            (v_acc.max(8.0), 2.5, "GPS with the receiver's velocity")
        } else {
            (v_acc.max(10.0), 6.0, "GPS, differenced")
        };
        let a = self.altitude(now_ms);
        if a.disagree {
            alt *= 2.0;
            vu *= 1.5;
        }
        if a.gps_altitude_dropout && !baro {
            alt *= 2.0;
            vu *= 2.0;
        }
        StateSigma {
            alt_m: alt,
            vu_mps: vu,
            source,
        }
    }

    /// The rocket state at the filter's newest time: like [`Self::sample`],
    /// but a barometer sample newer than the newest fix moves it on (the
    /// position carried by the horizontal velocity), so the path follows
    /// every fresh source, not only the fixes.
    pub fn latest(&self, phase: Phase) -> Option<Sample> {
        let last = self.last_gps?;
        let t = self.h.map_or(last.t_ms, |(_, _, t)| t.max(last.t_ms));
        let (ve, vn) = self.horizontal().unwrap_or((0.0, 0.0));
        let (alt, vu) = self
            .predict(t)
            .or_else(|| finite(last.alt_msl_m).map(|a| (a, 0.0)))?;
        let dt = (t - last.t_ms) as f64 / 1000.0;
        let o = Origin {
            lat_deg: last.lat_deg,
            lon_deg: last.lon_deg,
            alt_msl_m: 0.0,
        };
        let (lat, lon) = o.lat_lon(ve * dt, vn * dt);
        Some(Sample {
            t_ms: t,
            lat_deg: lat,
            lon_deg: lon,
            alt_msl_m: alt,
            ve_mps: ve,
            vn_mps: vn,
            vu_mps: vu,
            phase,
        })
    }

    /// The rocket state for the path predictor: the newest fix's position,
    /// the fused altitude and vertical rate, the horizontal velocity.
    pub fn sample(&self, phase: Phase) -> Option<Sample> {
        let last = self.last_gps?;
        let (ve, vn) = self.horizontal().unwrap_or((0.0, 0.0));
        let (alt, vu) = self
            .predict(last.t_ms)
            .or_else(|| finite(last.alt_msl_m).map(|a| (a, 0.0)))?;
        Some(Sample {
            t_ms: last.t_ms,
            lat_deg: last.lat_deg,
            lon_deg: last.lon_deg,
            alt_msl_m: alt,
            ve_mps: ve,
            vn_mps: vn,
            vu_mps: vu,
            phase,
        })
    }
}
