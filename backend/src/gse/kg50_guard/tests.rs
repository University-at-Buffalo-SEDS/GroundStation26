//! Which calibration changes touch the 50 kg cell.
use super::*;
use crate::loadcell::{self, LoadcellCalibrationFile};

fn calibrated() -> LoadcellCalibrationFile {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    let kg50 = cfg.extra_channels.entry("kg50".into()).or_default();
    kg50.linear.m = Some(100.0);
    kg50.linear.b = Some(0.0);
    cfg
}

#[test]
fn a_new_zero_span_or_input_of_the_50_kg_cell_is_a_change() {
    let before = calibrated();
    assert!(!kg50_changes(&before, &before.clone()));
    let mut zero = before.clone();
    loadcell::capture_zero(&mut zero, "kg50", 0.09);
    assert!(kg50_changes(&before, &zero), "a new zero");
    let mut span = before.clone();
    span.extra_channels.get_mut("kg50").unwrap().linear.m = Some(120.0);
    assert!(kg50_changes(&before, &span), "a new span");
    let mut input = before.clone();
    input.kg50_input = loadcell::Kg50Input::P6Differential;
    assert!(kg50_changes(&before, &input), "a new input");
    let mut removed = before.clone();
    removed.extra_channels.remove("kg50");
    assert!(kg50_changes(&before, &removed), "calibration removed");
}

#[test]
fn the_1000_kg_cell_or_the_metadata_alone_is_no_change() {
    let before = calibrated();
    let mut other = before.clone();
    loadcell::capture_zero(&mut other, "ch1", 0.3);
    other.revision += 7;
    other.full_mass_kg = Some(42.0);
    assert!(!kg50_changes(&before, &other));
}

#[test]
fn refused_only_while_the_tank_may_hold_nitrous() {
    let before = calibrated();
    let mut zero = before.clone();
    loadcell::capture_zero(&mut zero, "kg50", 0.09);
    assert_eq!(refusal(true, &before, &zero), Some(REFUSAL));
    assert_eq!(refusal(false, &before, &zero), None);
    assert_eq!(refusal(true, &before, &before.clone()), None);
    assert!(REFUSAL.contains("tank empty and vented"));
}
