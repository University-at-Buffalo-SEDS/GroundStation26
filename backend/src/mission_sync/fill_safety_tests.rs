//! An imported fill-source or 50 kg calibration change that the fill safety
//! refuses waits quietly (the worker's `break`), and goes once the tank is
//! empty: it is never an error that blocks the settings queued behind it.
use super::*;
use crate::fill_targets::FillSource;

fn pending(key: &str, expected: &Value, value: Value) -> paired_settings::coordinator::Pending {
    paired_settings::coordinator::Pending {
        key: key.into(),
        expected_local: expected.clone(),
        revision: paired_settings::Revision {
            clock: Default::default(),
            value,
        },
    }
}

#[tokio::test]
async fn an_imported_1000_kg_fill_source_waits_while_the_tank_may_hold_nitrous() {
    let state = crate::state::tests::test_app_state().await;
    let mut settings = Catalog::capture(&state).unwrap().settings.unwrap();
    settings.fill.fill_source = FillSource::Kg50;
    let local = settings.snapshot().unwrap();
    let mut next = settings.fill.clone();
    next.fill_source = FillSource::Kg1000Absolute;
    let change = pending(
        settings::FILL,
        &local[settings::FILL],
        serde_json::to_value(&next).unwrap(),
    );
    // No tank pressure: the tank may hold nitrous.
    {
        let gse = state.gse.lock().unwrap();
        assert!(fill_safety::fill_change_waits(&state, &gse, &settings, &change).unwrap());
    }
    // Empty and vented (fresh 0 psi): it goes.
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    {
        let gse = state.gse.lock().unwrap();
        assert!(!fill_safety::fill_change_waits(&state, &gse, &settings, &change).unwrap());
    }
    // Locked at the fill mass limit: it waits again.
    crate::gse::mass_lock::observe(&state, Some(9.0));
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    {
        let gse = state.gse.lock().unwrap();
        assert!(fill_safety::fill_change_waits(&state, &gse, &settings, &change).unwrap());
    }
    // Other fill settings, and other settings, never wait for this.
    let mut target = settings.fill.clone();
    target.nitrous.target_mass_kg = 8.2;
    let to_kg50 = pending(
        settings::FILL,
        &local[settings::FILL],
        serde_json::to_value(&target).unwrap(),
    );
    let limits = pending(
        settings::LIMITS,
        &local[settings::LIMITS],
        local[settings::LIMITS].clone(),
    );
    let gse = state.gse.lock().unwrap();
    assert!(!fill_safety::fill_change_waits(&state, &gse, &settings, &to_kg50).unwrap());
    assert!(!fill_safety::fill_change_waits(&state, &gse, &settings, &limits).unwrap());
}

#[test]
fn an_imported_50_kg_calibration_waits_while_the_tank_may_hold_nitrous() {
    let mut local = loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let kg50 = local.extra_channels.entry("kg50".into()).or_default();
    kg50.linear.m = Some(100.0);
    kg50.linear.b = Some(0.0);
    loadcell::normalize_calibration(&mut local);
    let mut peer = local.clone();
    loadcell::capture_zero(&mut peer, "kg50", 0.09);
    let before = loadcell::mission::snapshot(&local).unwrap();
    let incoming = loadcell::mission::snapshot(&peer).unwrap();
    let key = "calibration/kg50";
    assert_ne!(before[key], incoming[key]);
    let preview = loadcell::mission::replace(&local, key, &before[key], &incoming[key]).unwrap();
    assert!(fill_safety::calibration_change_waits(
        true, &local, &preview
    ));
    assert!(!fill_safety::calibration_change_waits(
        false, &local, &preview
    ));
    // The 1000 kg cell's calibration does not wait for the tank.
    let mut ch1 = local.clone();
    loadcell::capture_zero(&mut ch1, "ch1", 0.2);
    let incoming = loadcell::mission::snapshot(&ch1).unwrap();
    let preview = loadcell::mission::replace(
        &local,
        "calibration/ch1",
        &before["calibration/ch1"],
        &incoming["calibration/ch1"],
    )
    .unwrap();
    assert!(!fill_safety::calibration_change_waits(
        true, &local, &preview
    ));
}
