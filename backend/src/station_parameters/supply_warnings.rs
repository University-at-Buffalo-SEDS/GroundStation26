//! Supply warnings: a pressure set point above the regulator that feeds it.
//!
//! N2 and N2O have separate regulators. A nitrogen set point (the N2 fill
//! target, the GSE nitrogen test target, the Cold Flow target) above the N2
//! regulator set pressure cannot be reached. The nitrous tank target pressure
//! (`nitrous.target_pressure_psi`, "N2O fill target") depends on whether the
//! tank is supercharged (`tank_rule`, the one rule the apogee planner uses
//! too):
//! - supercharged (GSE Turbocharge configured: `turbocharge_max_added_mass_kg`
//!   set): nitrogen raises the tank to the target, so the N2 regulator caps it;
//! - not supercharged (Turbocharge off): the tank reaches at most the N2O
//!   regulator set pressure (and the N2O vapour pressure), so the N2O
//!   regulator caps it;
//! - not known (a relay station, which does not mirror the GSE settings, or
//!   before the GSE settings were first read): the N2 regulator, and the
//!   message says the state is not known.
//!
//! The regulator stops the supply first. The station says so; it never refuses,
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
    /// Fill targets: nitrous tank target pressure.
    pub n2o_fill_psi: Option<f64>,
    /// Whether the tank is supercharged with nitrogen (GSE Turbocharge
    /// configured); `None`: not known here.
    pub supercharge: Option<bool>,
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
    /// For the nitrous tank target only, which rule chose the regulator:
    /// `supercharge`, `no_supercharge` or `supercharge_unknown`; `null` for
    /// the nitrogen set points.
    pub basis: Option<&'static str>,
    pub message: String,
}

/// Which regulator caps the nitrous tank target pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TankRule {
    /// The regulator's station parameter id.
    pub regulator: &'static str,
    /// "N2 regulator" or "N2O regulator".
    pub regulator_name: &'static str,
    pub basis: &'static str,
    /// Why, appended to the message.
    pub reason: &'static str,
}

/// The rule for the nitrous tank target pressure, shared with the apogee
/// planner: supercharged, the N2 regulator; not supercharged, the N2O
/// regulator; not known, the N2 regulator (and the message says so).
pub fn tank_rule(supercharge: Option<bool>) -> TankRule {
    match supercharge {
        Some(true) => TankRule {
            regulator: N2_REGULATOR_SET_PSI,
            regulator_name: "N2 regulator",
            basis: "supercharge",
            reason: "the tank is supercharged with nitrogen, so the N2 regulator caps it",
        },
        Some(false) => TankRule {
            regulator: N2O_REGULATOR_SET_PSI,
            regulator_name: "N2O regulator",
            basis: "no_supercharge",
            reason: "Turbocharge is off, so the tank is not supercharged and reaches at most the N2O regulator set pressure and the N2O vapour pressure",
        },
        None => TankRule {
            regulator: N2_REGULATOR_SET_PSI,
            regulator_name: "N2 regulator",
            basis: "supercharge_unknown",
            reason: "whether the tank is supercharged is not known here, so it is checked against the N2 regulator",
        },
    }
}

/// "{what} {target} psi is above the {regulator} set pressure {psi} psi;
/// it can't be reached." The wording every supply warning uses.
fn above(what: &str, target_psi: f64, regulator_name: &str, regulator_psi: f64) -> String {
    format!(
        "{what} {} psi is above the {regulator_name} set pressure {} psi; it can't be reached",
        psi(target_psi),
        psi(regulator_psi)
    )
}

/// The nitrous tank warning text, for the station ("N2O fill target") and
/// the planner ("The plan's tank pressure target"): the same rule and words.
pub fn tank_message(
    what: &str,
    target_psi: f64,
    regulator_psi: f64,
    supercharge: Option<bool>,
) -> String {
    let rule = tank_rule(supercharge);
    format!(
        "{} ({}).",
        above(what, target_psi, rule.regulator_name, regulator_psi),
        rule.reason
    )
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
fn nitrogen_test(t: &Targets) -> Option<f64> {
    t.nitrogen_test_psi
}
fn cold_flow(t: &Targets) -> Option<f64> {
    t.cold_flow_psi
}

/// The nitrogen set points, always against the N2 regulator.
const N2_CHECKS: &[Check] = &[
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
];

/// The nitrous tank target pressure: its regulator follows `tank_rule`.
const TANK_TARGET_ID: &str = "n2o_fill_target";
const TANK_TARGET: &str = "N2O fill target";

/// A pressure as the station words it: whole psi without ".0", else one
/// decimal.
pub(crate) fn psi(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn regulator_label(id: &str) -> &'static str {
    super::definition(id).map_or("", |d| d.label)
}

/// Every set point above its regulator's set pressure, in a fixed order (the
/// nitrogen set points, then the nitrous tank target).
pub fn warnings(values: &Values, targets: &Targets) -> Vec<Warning> {
    let mut found: Vec<Warning> = N2_CHECKS
        .iter()
        .filter_map(|check| {
            let target_psi = (check.pick)(targets).filter(|v| v.is_finite())?;
            let regulator_psi = values.get(check.regulator);
            if !regulator_psi.is_finite() || target_psi <= regulator_psi {
                return None;
            }
            Some(Warning {
                id: check.id,
                target: check.target,
                target_psi,
                regulator: check.regulator,
                regulator_label: regulator_label(check.regulator),
                regulator_psi,
                sections: check.sections,
                basis: None,
                message: format!(
                    "{}.",
                    above(
                        check.target,
                        target_psi,
                        check.regulator_name,
                        regulator_psi
                    )
                ),
            })
        })
        .collect();
    let rule = tank_rule(targets.supercharge);
    if let Some(target_psi) = targets.n2o_fill_psi.filter(|v| v.is_finite()) {
        let regulator_psi = values.get(rule.regulator);
        if regulator_psi.is_finite() && target_psi > regulator_psi {
            found.push(Warning {
                id: TANK_TARGET_ID,
                target: TANK_TARGET,
                target_psi,
                regulator: rule.regulator,
                regulator_label: regulator_label(rule.regulator),
                regulator_psi,
                // The Turbocharge setting that decides the rule is under
                // Sequences & limits.
                sections: &["mission", "sequences"],
                basis: Some(rule.basis),
                message: tank_message(TANK_TARGET, target_psi, regulator_psi, targets.supercharge),
            });
        }
    }
    found
}

/// The GSE set points (nitrogen test, Cold Flow) and whether the tank is
/// supercharged: Turbocharge is configured (a maximum added nitrogen mass is
/// set; unset disables it).
fn gse_targets(config: &gse_sequence::Config) -> (Option<f64>, Option<f64>, Option<bool>) {
    let nitrogen = config.nitrogen_target_psi();
    (
        Some(f64::from(nitrogen)).filter(|v| *v > 0.0),
        config.cold_flow_target_psi.map(f64::from),
        Some(config.turbocharge_max_added_mass_kg.is_some()),
    )
}

/// Whether the tank is supercharged, from the GSE settings (`None` on a relay
/// station, which does not mirror them). Waits for the GSE lock; only request
/// handlers call it.
pub fn supercharge(state: &AppState) -> Option<bool> {
    if crate::rrls::is_rrls() {
        return None;
    }
    let config = state
        .gse
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .engine
        .config
        .clone();
    gse_targets(&config).2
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
        (
            targets.nitrogen_test_psi,
            targets.cold_flow_psi,
            targets.supercharge,
        ) = gse_targets(&config);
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
        let mut gse = (None, None, None);
        let mut shown: Vec<Warning> = Vec::new();
        loop {
            let mut targets = Targets::default();
            fill_targets(&state, &mut targets);
            if !crate::rrls::is_rrls() {
                if let Ok(held) = state.gse.try_lock() {
                    gse = gse_targets(&held.engine.config);
                }
                (
                    targets.nitrogen_test_psi,
                    targets.cold_flow_psi,
                    targets.supercharge,
                ) = gse;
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

    /// Turbocharge off (the GSE default): the tank is not supercharged.
    fn targets(n2: f64, n2o: f64) -> Targets {
        Targets {
            n2_fill_psi: Some(n2),
            n2o_fill_psi: Some(n2o),
            supercharge: Some(false),
            nitrogen_test_psi: Some(500.0),
            cold_flow_psi: None,
        }
    }

    #[test]
    fn defaults_warn_about_nothing() {
        // Default fill targets (N2 500, N2O 750 psi) and GSE nitrogen test
        // (500 psi) are within the default regulators (1000 and 750 psi),
        // whatever the supercharge state.
        for supercharge in [Some(false), Some(true), None] {
            let t = Targets {
                supercharge,
                ..targets(500.0, 750.0)
            };
            assert_eq!(warnings(&Values::default(), &t), []);
        }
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
        assert_eq!(w.basis, None);
    }

    #[test]
    fn without_supercharge_the_tank_target_is_capped_by_the_n2o_regulator() {
        let found = warnings(&values(1000.0, 700.0), &targets(500.0, 750.0));
        assert_eq!(
            found.iter().map(|w| w.message.as_str()).collect::<Vec<_>>(),
            [
                "N2O fill target 750 psi is above the N2O regulator set pressure 700 psi; it can't be reached (Turbocharge is off, so the tank is not supercharged and reaches at most the N2O regulator set pressure and the N2O vapour pressure)."
            ]
        );
        let w = &found[0];
        assert_eq!(
            (w.id, w.regulator, w.regulator_label, w.basis),
            (
                "n2o_fill_target",
                N2O_REGULATOR_SET_PSI,
                "N2O regulator set pressure",
                Some("no_supercharge")
            )
        );
        assert_eq!(w.sections, ["mission", "sequences"]);
        // The N2 regulator does not cap it: a 900 psi target under an 800
        // psi N2 regulator and a 1000 psi N2O regulator is fine.
        assert_eq!(warnings(&values(800.0, 1000.0), &targets(500.0, 900.0)), []);
    }

    #[test]
    fn with_supercharge_the_tank_target_is_capped_by_the_n2_regulator() {
        let t = Targets {
            supercharge: Some(true),
            ..targets(500.0, 900.0)
        };
        // N2O regulator below the target does not matter: nitrogen raises the tank.
        assert_eq!(warnings(&values(1000.0, 700.0), &t), []);
        let found = warnings(&values(800.0, 1000.0), &t);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].message,
            "N2O fill target 900 psi is above the N2 regulator set pressure 800 psi; it can't be reached (the tank is supercharged with nitrogen, so the N2 regulator caps it)."
        );
        assert_eq!(
            (found[0].regulator, found[0].basis),
            (N2_REGULATOR_SET_PSI, Some("supercharge"))
        );
    }

    #[test]
    fn an_unknown_supercharge_state_checks_the_n2_regulator_and_says_so() {
        let t = Targets {
            supercharge: None,
            ..targets(500.0, 900.0)
        };
        let found = warnings(&values(800.0, 1000.0), &t);
        assert_eq!(
            found[0].message,
            "N2O fill target 900 psi is above the N2 regulator set pressure 800 psi; it can't be reached (whether the tank is supercharged is not known here, so it is checked against the N2 regulator)."
        );
        assert_eq!(found[0].basis, Some("supercharge_unknown"));
        assert_eq!(tank_rule(None).regulator, N2_REGULATOR_SET_PSI);
    }

    #[test]
    fn the_planner_and_the_station_share_the_tank_wording() {
        assert_eq!(
            tank_message("The plan's tank pressure target", 905.0, 800.0, Some(true)),
            "The plan's tank pressure target 905 psi is above the N2 regulator set pressure 800 psi; it can't be reached (the tank is supercharged with nitrogen, so the N2 regulator caps it)."
        );
    }

    #[test]
    fn supercharge_follows_the_turbocharge_setting() {
        let mut config = gse_sequence::Config::default();
        assert_eq!(gse_targets(&config).2, Some(false));
        config.turbocharge_max_added_mass_kg = Some(0.3);
        assert_eq!(gse_targets(&config).2, Some(true));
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
            supercharge: Some(false),
            nitrogen_test_psi: None,
            cold_flow_psi: Some(f64::NAN),
        };
        assert_eq!(warnings(&values(1000.0, 0.0), &t), []);
        let t = Targets {
            n2o_fill_psi: Some(750.0),
            ..t
        };
        assert_eq!(warnings(&values(1000.0, 750.0), &t), []);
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
        // Turbocharge switched on: the tank warning moves to the N2 regulator.
        let off = warnings(&values(800.0, 700.0), &targets(500.0, 750.0));
        let on = warnings(
            &values(800.0, 700.0),
            &Targets {
                supercharge: Some(true),
                ..targets(500.0, 750.0)
            },
        );
        assert_eq!((off.len(), on.len()), (1, 0));
        let (raised, cleared) = changes(&off, &on);
        assert!(raised.is_empty());
        assert_eq!(
            cleared,
            ["N2O fill target is no longer above the N2O regulator set pressure."]
        );
    }
}
