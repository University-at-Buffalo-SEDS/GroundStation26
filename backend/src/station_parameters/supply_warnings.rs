//! Supply warnings: a pressure set point above the regulator that feeds it.
//!
//! A nitrogen set point (the N2 fill target, the GSE nitrogen test target, the
//! Cold Flow target) above the N2 regulator set pressure, or the nitrous fill
//! target above the N2O regulator set pressure, cannot be reached: the
//! regulator stops the supply first. The station says so; it never refuses,
//! changes or delays anything because of it (no fill, vent, dump, abort or
//! Launch decision reads these warnings, and the monitor below never waits for
//! the GSE lock).
//!
//! The warnings are served with the parameter list (`warnings` in
//! `GET /api/station/parameters`, each naming the Settings sections where its
//! values are edited) and posted on the station's warning channel when one
//! appears, changes or clears (`monitor`).
use super::{N2_REGULATOR_SET_PSI, N2O_REGULATOR_SET_PSI, Values};
use crate::state::AppState;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// The set points the station is asked to reach (psi; `None`: not set or not
/// known here).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Targets {
    /// Fill targets: nitrogen target pressure.
    pub n2_fill_psi: Option<f64>,
    /// Fill targets: nitrous target pressure.
    pub n2o_fill_psi: Option<f64>,
    /// GSE settings: the nitrogen test's final step, above the empty-tank
    /// baseline.
    pub nitrogen_test_psi: Option<f64>,
    /// GSE settings: the separate Cold Flow nitrogen target.
    pub cold_flow_psi: Option<f64>,
}

/// One set point above its regulator.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Warning {
    pub id: &'static str,
    /// The set point, as the operator knows it ("N2 fill target").
    pub target: &'static str,
    pub target_psi: f64,
    /// The regulator's station parameter id.
    pub regulator: &'static str,
    /// "N2 regulator set pressure".
    pub regulator_label: &'static str,
    pub regulator_psi: f64,
    /// The Settings > Ground Station sections where the two values are
    /// edited (`mission` is Fill & launch, `sequences` is Sequences & limits).
    pub sections: &'static [&'static str],
    pub message: String,
}

struct Check {
    id: &'static str,
    target: &'static str,
    regulator: &'static str,
    regulator_name: &'static str,
    sections: &'static [&'static str],
    pick: fn(&Targets) -> Option<f64>,
}

fn n2_fill(t: &Targets) -> Option<f64> {
    t.n2_fill_psi
}
fn n2o_fill(t: &Targets) -> Option<f64> {
    t.n2o_fill_psi
}
fn nitrogen_test(t: &Targets) -> Option<f64> {
    t.nitrogen_test_psi
}
fn cold_flow(t: &Targets) -> Option<f64> {
    t.cold_flow_psi
}

const CHECKS: &[Check] = &[
    Check {
        id: "n2_fill_target",
        target: "N2 fill target",
        regulator: N2_REGULATOR_SET_PSI,
        regulator_name: "N2 regulator",
        sections: &["mission"],
        pick: n2_fill,
    },
    Check {
        id: "nitrogen_test_target",
        target: "GSE nitrogen test target",
        regulator: N2_REGULATOR_SET_PSI,
        regulator_name: "N2 regulator",
        sections: &["sequences", "mission"],
        pick: nitrogen_test,
    },
    Check {
        id: "cold_flow_target",
        target: "Cold Flow nitrogen target",
        regulator: N2_REGULATOR_SET_PSI,
        regulator_name: "N2 regulator",
        sections: &["sequences", "mission"],
        pick: cold_flow,
    },
    Check {
        id: "n2o_fill_target",
        target: "N2O fill target",
        regulator: N2O_REGULATOR_SET_PSI,
        regulator_name: "N2O regulator",
        sections: &["mission"],
        pick: n2o_fill,
    },
];

/// A pressure as the station words it: whole psi without ".0", else one
/// decimal.
pub(crate) fn psi(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// Every set point above its regulator's set pressure, in a fixed order.
pub fn warnings(values: &Values, targets: &Targets) -> Vec<Warning> {
    CHECKS
        .iter()
        .filter_map(|check| {
            let target_psi = (check.pick)(targets).filter(|v| v.is_finite())?;
            let regulator_psi = values.get(check.regulator);
            if !regulator_psi.is_finite() || target_psi <= regulator_psi {
                return None;
            }
            let regulator_label = super::definition(check.regulator).map_or("", |d| d.label);
            Some(Warning {
                id: check.id,
                target: check.target,
                target_psi,
                regulator: check.regulator,
                regulator_label,
                regulator_psi,
                sections: check.sections,
                message: format!(
                    "{} {} psi is above the {} set pressure {} psi; it can't be reached.",
                    check.target,
                    psi(target_psi),
                    check.regulator_name,
                    psi(regulator_psi)
                ),
            })
        })
        .collect()
}

fn gse_targets(config: &gse_sequence::Config) -> (Option<f64>, Option<f64>) {
    let nitrogen = config.nitrogen_target_psi();
    (
        Some(f64::from(nitrogen)).filter(|v| *v > 0.0),
        config.cold_flow_target_psi.map(f64::from),
    )
}

fn fill_targets(state: &AppState, targets: &mut Targets) {
    let fill = state
        .fill_targets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    targets.n2_fill_psi = Some(f64::from(fill.nitrogen.target_pressure_psi));
    targets.n2o_fill_psi = Some(f64::from(fill.nitrous.target_pressure_psi));
}

/// The station's set points now. Waits for the GSE lock as `GET
/// /api/gse/config` does; only request handlers call it.
pub fn targets(state: &AppState) -> Targets {
    let mut targets = Targets::default();
    fill_targets(state, &mut targets);
    // A relay station does not mirror the primary's GSE settings.
    if !crate::rrls::is_rrls() {
        let config = state
            .gse
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .engine
            .config
            .clone();
        (targets.nitrogen_test_psi, targets.cold_flow_psi) = gse_targets(&config);
    }
    targets
}

/// The warnings now, for the served list.
pub fn current(state: &AppState) -> Vec<Warning> {
    warnings(&super::current(), &targets(state))
}

/// What to post when the warnings change: each new or changed warning, and a
/// note for each one that cleared.
pub fn changes(before: &[Warning], after: &[Warning]) -> (Vec<String>, Vec<String>) {
    let raised = after
        .iter()
        .filter(|w| !before.contains(w))
        .map(|w| w.message.clone())
        .collect();
    let cleared = before
        .iter()
        .filter(|w| !after.iter().any(|a| a.id == w.id))
        .map(|w| format!("{} is no longer above the {}.", w.target, w.regulator_label))
        .collect();
    (raised, cleared)
}

/// Watches the set points and the regulator set pressures once a second and
/// posts a warning when a set point is (or goes) above its regulator, and a
/// note when it no longer is. It only tries the GSE lock: when a command
/// holds it, the last GSE set points are used, so it never waits on (or
/// delays) a fill, a sequence or Manual Abort.
pub fn spawn_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut gse = (None, None);
        let mut shown: Vec<Warning> = Vec::new();
        loop {
            let mut targets = Targets::default();
            fill_targets(&state, &mut targets);
            if !crate::rrls::is_rrls() {
                if let Ok(held) = state.gse.try_lock() {
                    gse = gse_targets(&held.engine.config);
                }
                (targets.nitrogen_test_psi, targets.cold_flow_psi) = gse;
            }
            let now = warnings(&super::current(), &targets);
            if now != shown {
                let (raised, cleared) = changes(&shown, &now);
                for text in raised {
                    log::warn!("{text}");
                    crate::web::emit_warning(&state, text.clone());
                    state.add_temporary_notification(text);
                }
                for text in cleared {
                    log::info!("{text}");
                    crate::web::emit_notification_warning(&state, text);
                }
                shown = now;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(n2: f64, n2o: f64) -> Values {
        let mut values = Values::default();
        values.0.insert(N2_REGULATOR_SET_PSI, n2);
        values.0.insert(N2O_REGULATOR_SET_PSI, n2o);
        values
    }

    fn targets(n2: f64, n2o: f64) -> Targets {
        Targets {
            n2_fill_psi: Some(n2),
            n2o_fill_psi: Some(n2o),
            nitrogen_test_psi: Some(500.0),
            cold_flow_psi: None,
        }
    }

    #[test]
    fn defaults_warn_about_nothing() {
        // Default fill targets (N2 500, N2O 750 psi) and GSE nitrogen test
        // (500 psi) are within the default regulators (1000 and 750 psi).
        assert_eq!(warnings(&Values::default(), &targets(500.0, 750.0)), []);
    }

    #[test]
    fn a_target_above_its_regulator_warns_with_both_values() {
        let found = warnings(&values(1000.0, 750.0), &targets(1100.0, 750.0));
        assert_eq!(found.len(), 1);
        let w = &found[0];
        assert_eq!(
            w.message,
            "N2 fill target 1100 psi is above the N2 regulator set pressure 1000 psi; it can't be reached."
        );
        assert_eq!((w.target_psi, w.regulator_psi), (1100.0, 1000.0));
        assert_eq!(w.regulator, N2_REGULATOR_SET_PSI);
        assert_eq!(w.sections, ["mission"]);

        let found = warnings(&values(1000.0, 700.0), &targets(500.0, 750.0));
        assert_eq!(
            found.iter().map(|w| w.message.as_str()).collect::<Vec<_>>(),
            [
                "N2O fill target 750 psi is above the N2O regulator set pressure 700 psi; it can't be reached."
            ]
        );
    }

    #[test]
    fn gse_nitrogen_targets_are_checked_against_the_n2_regulator() {
        let mut t = targets(500.0, 700.0);
        t.nitrogen_test_psi = Some(950.5);
        t.cold_flow_psi = Some(1200.0);
        let found = warnings(&values(900.0, 750.0), &t);
        assert_eq!(
            found.iter().map(|w| w.id).collect::<Vec<_>>(),
            ["nitrogen_test_target", "cold_flow_target"]
        );
        assert_eq!(
            found[0].message,
            "GSE nitrogen test target 950.5 psi is above the N2 regulator set pressure 900 psi; it can't be reached."
        );
        assert_eq!(found[1].sections, ["sequences", "mission"]);
    }

    #[test]
    fn equal_is_not_above_and_unset_targets_are_skipped() {
        let t = Targets {
            n2_fill_psi: Some(1000.0),
            n2o_fill_psi: None,
            nitrogen_test_psi: None,
            cold_flow_psi: Some(f64::NAN),
        };
        assert_eq!(warnings(&values(1000.0, 0.0), &t), []);
    }

    #[test]
    fn changes_post_new_changed_and_cleared_warnings() {
        let first = warnings(&values(1000.0, 750.0), &targets(1100.0, 750.0));
        let (raised, cleared) = changes(&[], &first);
        assert_eq!(raised, [first[0].message.clone()]);
        assert!(cleared.is_empty());
        // The regulator changes but the target is still above: posted again with the new value.
        let second = warnings(&values(1050.0, 750.0), &targets(1100.0, 750.0));
        let (raised, cleared) = changes(&first, &second);
        assert_eq!(
            raised,
            [
                "N2 fill target 1100 psi is above the N2 regulator set pressure 1050 psi; it can't be reached."
            ]
        );
        assert!(cleared.is_empty());
        // Raised to the target: cleared.
        let third = warnings(&values(1100.0, 750.0), &targets(1100.0, 750.0));
        let (raised, cleared) = changes(&second, &third);
        assert!(raised.is_empty());
        assert_eq!(
            cleared,
            ["N2 fill target is no longer above the N2 regulator set pressure."]
        );
        assert_eq!(changes(&third, &third), (vec![], vec![]));
    }
}
