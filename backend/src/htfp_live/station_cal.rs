//! The station calibrates the HTFP's raw volts itself (station-owned HTFP
//! calibration, section 2.6 of docs/integration/htfp-live-ingest.md).
//!
//! Per sample and per value: with a usable station channel and its raw volts,
//! the station computes the value (`htfp_kg1000` -> kg1000, `htfp_kg50` ->
//! kg50, `htfp_pt` -> the PT's psi, put in `tank_psi` or `chamber_psi` by the
//! `pressure_role`, none while `off`); without a usable station channel it
//! keeps the HTFP's calibrated field. `load_kg` is recomputed with the same
//! KG50 unloading the HTFP uses (thrust_load.rs, section 1) whenever either
//! cell came from the station. A station value outside the field's range is
//! null. The source of each value (station revision or HTFP) is recorded as
//! `HTFP_LIVE_SOURCE` whenever it changes.
use super::calibration::{Store, usable};
use super::{
    CHAMBER_PSI_RANGE, KG50_RANGE, KG1000_RANGE, LOAD_RANGE, Reading, TANK_PSI_RANGE, in_range,
};
use crate::chamber_source::PressureRole;
use crate::loadcell::eval_generic_channel;

/// Recorded (sender `HTFP`) at the first sample and whenever a source
/// changes: `[kg1000, kg50, load_kg, psi]`, each the station HTFP
/// calibration revision the value was computed with, [`FROM_HTFP`] for the
/// HTFP's own value, or null for no value.
pub const SOURCE_DATA_TYPE: &str = "HTFP_LIVE_SOURCE";
pub const FROM_HTFP: f32 = -1.0;

/// Per-stream state: the KG50 history of the load's unloading term.
#[derive(Default)]
pub(super) struct StationCal {
    thrust: crate::thrust_load::Live,
    kg50_last_ms: Option<i64>,
}

impl std::fmt::Debug for StationCal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StationCal")
            .field("kg50_last_ms", &self.kg50_last_ms)
            .finish()
    }
}

/// The station's value of `channel` at `volts` within `range`: Some(Some(v))
/// computed, Some(None) computed but invalid, None no usable station channel
/// or no volts (the HTFP's value stands).
fn station_value(
    store: &Store,
    channel: &str,
    volts: Option<f32>,
    range: (f64, f64),
) -> Option<Option<f32>> {
    let channel = store.channels.get(channel).filter(|c| usable(c))?;
    let volts = volts?;
    Some(eval_generic_channel(channel, volts).filter(|v| in_range(f64::from(*v), range)))
}

impl StationCal {
    /// Rewrites the readings' calibrated values (and their `source`).
    /// `t0_ms`: the launch clock's T0 in the samples' (GS network) time.
    pub(super) fn apply(
        &mut self,
        readings: &mut [Reading],
        role: PressureRole,
        kg50_absent: bool,
        store: &Store,
        t0_ms: Option<i64>,
    ) {
        let revision = store.revision as f32;
        let station_kg50 = store.channels.get("htfp_kg50").is_some_and(usable);
        for r in readings {
            let htfp = |v: f32| v.is_finite().then_some(v);
            let mut source = [None; 4];
            let mut pick =
                |i: usize, station: Option<Option<f32>>, theirs: Option<f32>| match station {
                    Some(value) => {
                        source[i] = value.map(|_| revision);
                        value
                    }
                    None => {
                        source[i] = theirs.map(|_| FROM_HTFP);
                        theirs
                    }
                };
            let s1000 = station_value(store, "htfp_kg1000", r.volts[0], KG1000_RANGE);
            let s50 = station_value(store, "htfp_kg50", r.volts[1], KG50_RANGE);
            let station_cells = s1000.is_some() || s50.is_some();
            let kg1000 = pick(0, s1000, htfp(r.cells[0]));
            let kg50 = pick(1, s50, htfp(r.cells[1]));
            if let Some(kg) = kg50
                && self.kg50_last_ms.is_none_or(|t| r.utc_ms > t)
            {
                self.thrust.observe_kg50(r.utc_ms, kg);
                self.kg50_last_ms = Some(r.utc_ms);
            }
            let load = if station_cells {
                // No KG50 at all (none calibrated anywhere): KG1000 alone.
                let kg50_expected = !(kg50_absent && !station_kg50);
                let value = kg1000
                    .and_then(|kg| {
                        if kg50_expected {
                            self.thrust.load(r.utc_ms, kg, t0_ms)
                        } else {
                            Some(kg)
                        }
                    })
                    .filter(|v| in_range(f64::from(*v), LOAD_RANGE));
                source[2] = value.map(|_| revision);
                value
            } else {
                let theirs = htfp(r.cells[2]);
                source[2] = theirs.map(|_| FROM_HTFP);
                theirs
            };
            let range = if role == PressureRole::Chamber {
                CHAMBER_PSI_RANGE
            } else {
                TANK_PSI_RANGE
            };
            let theirs = r.tank_psi.or(r.chamber_psi);
            let station_psi = match role {
                PressureRole::Off => None,
                _ => station_value(store, "htfp_pt", r.volts[2], range),
            };
            let mut psi_source = [None; 1];
            let psi = match station_psi {
                Some(value) => {
                    psi_source[0] = value.map(|_| revision);
                    value
                }
                None => {
                    psi_source[0] = theirs.map(|_| FROM_HTFP);
                    theirs
                }
            };
            source[3] = psi_source[0];
            r.cells = [kg1000, kg50, load].map(|v| v.unwrap_or(f32::NAN));
            r.tank_psi = psi.filter(|_| role == PressureRole::OxTank);
            r.chamber_psi = psi.filter(|_| role == PressureRole::Chamber);
            r.source = source;
        }
    }
}
