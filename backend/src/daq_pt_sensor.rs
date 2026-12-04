//! "No sensor" status of the DAQ's 0-5 V pressure transducer inputs
//! (`COMBUSTION_CHAMBER_SENSOR_STATUS`, docs/data-pipeline.md "Chamber PT").
//!
//! The equivalent of the tank PT's railed test (`crate::tank_source::Tracker`,
//! which also judges the HTFP PT): a reading at or beyond the ADC rails, or
//! outside the band a working transducer can produce, for half or more of the
//! last second's readings is no sensor. It is judged on the connector voltage
//! the DAQ reports, never on the pressure, with time qualification and
//! hysteresis:
//!
//! * **Set**: over the last second (at least [`MIN_SAMPLES`] readings, a whole
//!   second since the last gap), half or more are over range (the ADC
//!   beyond its full scale, a ±inf marker) or outside
//!   [`Band::set_low_v`]..[`Band::set_high_v`].
//! * **Clear**: a whole judged second with every reading inside
//!   [`Band::clear_low_v`]..[`Band::clear_high_v`].
//!
//! The band of the PX309-1KG5V (0-5 V, ±2 % FS = ±0.1 V) is widened for the
//! DAQ's MCP3564R reference: it reads about 2.2 V against the configured
//! 2.4 V until its December 2026 repair, so every DAQ volt reads up to ~9 %
//! high (a full-scale 5.1 V output reads ~5.56 V). Nothing a working
//! transducer can output, with that error, crosses the set limits.
//!
//! What it cannot see: with the P4 divider (10k:1k to ground) an unplugged
//! input reads about 0 V, the same as a connected PT at 0 psig; that case is
//! the DAQ's own `chamber_no_signal` check (burn window only) and stays
//! there.
//!
//! Display and record only. The status is a telemetry row of its own beside
//! the unchanged pressure, voltage and raw rows; nothing that acts (Abort,
//! automatic abort, the DAQ's dead chamber PT check, the chamber source rule,
//! fill, the Launch gate, sequencing, alerts) reads it.
use std::collections::VecDeque;
use std::sync::Mutex;

/// The status row of the DAQ chamber PT (sender `DAQ`).
pub const CHAMBER_STATUS_DATA_TYPE: &str = "COMBUSTION_CHAMBER_SENSOR_STATUS";
/// Status values: a transducer reading, or no sensor.
pub const STATUS_OK: f32 = 0.0;
pub const STATUS_NO_SENSOR: f32 = 1.0;
/// Judged over the readings of the last second, as the tank PT's railed test.
pub const SPAN_MS: i64 = 1_000;
pub const MIN_SAMPLES: usize = 5;
/// A gap longer than this restarts the judgement (and clears the status).
pub const GAP_MS: i64 = 1_000;

/// The connector-voltage limits of one transducer type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub set_low_v: f32,
    pub set_high_v: f32,
    pub clear_low_v: f32,
    pub clear_high_v: f32,
}

/// OMEGA PX309-1KG5V (0-5 V): the DAQ chamber PT.
pub const PX309_0_5V: Band = Band {
    set_low_v: -0.5,
    set_high_v: 6.0,
    clear_low_v: -0.3,
    clear_high_v: 5.75,
};

#[derive(Clone, Debug)]
pub struct Detector {
    band: Band,
    /// The last second: (t, outside the set band, inside the clear band).
    recent: VecDeque<(i64, bool, bool)>,
    since_gap_ms: Option<i64>,
    last_ms: Option<i64>,
    no_sensor: bool,
}

impl Detector {
    pub fn new(band: Band) -> Self {
        Self {
            band,
            recent: VecDeque::new(),
            since_gap_ms: None,
            last_ms: None,
            no_sensor: false,
        }
    }

    /// One reading's connector volts (±inf: over range) at `t_ms`; returns
    /// the status after it.
    pub fn observe(&mut self, t_ms: i64, volts: f32) -> f32 {
        if self
            .last_ms
            .is_none_or(|last| t_ms < last || t_ms - last > GAP_MS)
        {
            self.recent.clear();
            self.since_gap_ms = Some(t_ms);
            self.no_sensor = false;
        }
        self.last_ms = Some(t_ms);
        let b = self.band;
        let beyond = !volts.is_finite() || volts <= b.set_low_v || volts >= b.set_high_v;
        let inside = volts.is_finite() && volts > b.clear_low_v && volts < b.clear_high_v;
        self.recent.push_back((t_ms, beyond, inside));
        while self
            .recent
            .front()
            .is_some_and(|&(t, _, _)| t <= t_ms - SPAN_MS)
        {
            self.recent.pop_front();
        }
        let judged = self.recent.len() >= MIN_SAMPLES
            && self.since_gap_ms.is_some_and(|s| t_ms - s >= SPAN_MS);
        if judged {
            let beyond = self.recent.iter().filter(|r| r.1).count();
            if !self.no_sensor && beyond * 2 >= self.recent.len() {
                self.no_sensor = true;
            } else if self.no_sensor && self.recent.iter().all(|r| r.2) {
                self.no_sensor = false;
            }
        }
        if self.no_sensor {
            STATUS_NO_SENSOR
        } else {
            STATUS_OK
        }
    }
}

/// The status row for the chamber rows of one DAQ packet: judged on its
/// `COMBUSTION_CHAMBER_VOLTAGE` value (or over-range marker). None when the
/// packet carries no chamber reading (PT not installed, no data).
pub fn chamber_status_row(
    detector: &mut Detector,
    t_ms: i64,
    rows: &[(String, Vec<Option<f32>>)],
) -> Option<(String, Vec<Option<f32>>)> {
    let volts = rows
        .iter()
        .find(|(kind, _)| kind == "COMBUSTION_CHAMBER_VOLTAGE")
        .and_then(|(_, values)| values.first().copied().flatten())?;
    let status = detector.observe(t_ms, volts);
    Some((CHAMBER_STATUS_DATA_TYPE.into(), vec![Some(status)]))
}

static CHAMBER: Mutex<Option<Detector>> = Mutex::new(None);

/// [`chamber_status_row`] against the station's DAQ chamber PT detector.
pub fn live_chamber_status_row(
    t_ms: i64,
    rows: &[(String, Vec<Option<f32>>)],
) -> Option<(String, Vec<Option<f32>>)> {
    let mut guard = CHAMBER.lock().unwrap_or_else(|p| p.into_inner());
    let detector = guard.get_or_insert_with(|| Detector::new(PX309_0_5V));
    chamber_status_row(detector, t_ms, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Readings every 20 ms from `from` to `to`; the last status.
    fn feed(d: &mut Detector, from: i64, to: i64, volts: f32) -> f32 {
        let mut status = STATUS_OK;
        let mut t = from;
        while t <= to {
            status = d.observe(t, volts);
            t += 20;
        }
        status
    }

    #[test]
    fn a_working_pt_with_the_reference_error_is_never_no_sensor() {
        let mut d = Detector::new(PX309_0_5V);
        // 0 psig, a full-scale output reading 9 % high, a slight negative
        // offset: all a working transducer.
        for volts in [0.0, 0.017, 4.49, 5.1 * 1.091, -0.11] {
            assert_eq!(feed(&mut d, 0, 5_000, volts), STATUS_OK, "{volts} V");
        }
    }

    #[test]
    fn railed_or_out_of_band_for_a_second_is_no_sensor_with_hysteresis() {
        for volts in [f32::INFINITY, f32::NEG_INFINITY, 7.0, -1.0] {
            let mut d = Detector::new(PX309_0_5V);
            feed(&mut d, 0, 1_000, 2.0);
            // Not before half of a second's readings are beyond the band.
            assert_eq!(feed(&mut d, 1_020, 1_400, volts), STATUS_OK, "{volts}");
            assert_eq!(
                feed(&mut d, 1_420, 2_000, volts),
                STATUS_NO_SENSOR,
                "{volts}"
            );
            // Back between the set and clear limits: still no sensor.
            assert_eq!(feed(&mut d, 2_020, 4_000, 5.9), STATUS_NO_SENSOR);
            // A whole second inside the clear band clears it.
            assert_eq!(feed(&mut d, 4_020, 4_900, 3.0), STATUS_NO_SENSOR);
            assert_eq!(feed(&mut d, 4_920, 5_100, 3.0), STATUS_OK);
        }
    }

    #[test]
    fn a_short_spike_or_a_fresh_start_is_not_judged() {
        let mut d = Detector::new(PX309_0_5V);
        feed(&mut d, 0, 2_000, 1.0);
        // 200 ms over range in a second of good readings.
        assert_eq!(feed(&mut d, 2_020, 2_220, f32::INFINITY), STATUS_OK);
        assert_eq!(feed(&mut d, 2_240, 3_000, 1.0), STATUS_OK);
        // A fresh stream is judged only after a whole second.
        let mut d = Detector::new(PX309_0_5V);
        assert_eq!(feed(&mut d, 0, 900, f32::INFINITY), STATUS_OK);
        assert_eq!(feed(&mut d, 920, 1_000, f32::INFINITY), STATUS_NO_SENSOR);
        // A gap restarts the judgement.
        assert_eq!(d.observe(5_000, 2.0), STATUS_OK);
    }

    #[test]
    fn the_status_row_follows_the_voltage_row_only() {
        let mut d = Detector::new(PX309_0_5V);
        let rows = |volts: Option<f32>| {
            let mut rows = vec![("COMBUSTION_CHAMBER_PRESSURE".to_string(), vec![Some(1.0)])];
            if let Some(v) = volts {
                rows.push(("COMBUSTION_CHAMBER_VOLTAGE".to_string(), vec![Some(v)]));
            }
            rows
        };
        assert_eq!(
            chamber_status_row(&mut d, 0, &rows(Some(1.0))),
            Some((CHAMBER_STATUS_DATA_TYPE.into(), vec![Some(STATUS_OK)]))
        );
        // PT not installed: no voltage row, no status.
        assert_eq!(chamber_status_row(&mut d, 20, &rows(None)), None);
    }
}
