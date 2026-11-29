use super::*;
#[test]
fn repeated_topup_preserves_original_inventory_and_context() {
    let config = Config {
        turbocharge_max_added_mass_kg: Some(0.3),
        pressure_ceiling_psi: Some(900.0),
        ..Config::default()
    };
    let ctx = Context {
        reset_generation: 1,
        qualification_generation: 2,
        configuration: [3; 32],
    };
    let capture = Capture {
        value: 10.0,
        at_ms: 100,
    };
    let evidence = Evidence {
        context: ctx,
        nitrous_target_mass_kg: 10.0,
        pressure_target_psi: 745.0,
        pressure_deadband_psi: 12.0,
        max_added_nitrogen_mass_kg: 0.3,
        before_mass: capture,
        before_pressure: Capture {
            value: 100.0,
            ..capture
        },
        reached_pressure: Capture {
            value: 745.0,
            ..capture
        },
        after_mass: Capture {
            value: 10.2,
            ..capture
        },
        after_pressure: Capture {
            value: 745.0,
            ..capture
        },
        added_mass_kg: 0.2,
        completed_at_ms: 100,
        mass_samples: 10,
        closed_valves_at_ms: [100; 5],
    };
    let input = Inputs {
        now_ms: 200,
        pressure: Some(Sample {
            value: 700.0,
            at_ms: 200,
        }),
        valves: [None; 5],
        prelaunch: true,
        interlock: true,
    };
    let mass = Some(Sample {
        value: 10.2,
        at_ms: 200,
    });
    let (mut controller, _) =
        Controller::start_with_inventory(&config, 10.0, 745.0, input, mass, ctx, Some(&evidence))
            .unwrap();
    let update = controller.tick(
        input,
        Some(Sample {
            value: 10.31,
            at_ms: 200,
        }),
        ctx,
    );
    assert!(
        update.cancelled.is_some(),
        "a repeated run cannot allocate a fresh0.3kg allowance"
    );
    let mut changed = ctx;
    changed.reset_generation += 1;
    assert!(
        Controller::start_with_inventory(
            &config,
            10.0,
            745.0,
            input,
            mass,
            changed,
            Some(&evidence)
        )
        .is_err()
    );
    assert!(
        Controller::start_with_inventory(&config, 10.0, 746.0, input, mass, ctx, Some(&evidence))
            .is_err(),
        "context must bind pressure target too"
    );
}
#[test]
fn pressure_ceiling_is_explicit_severe_hazard_but_launch_inhibit_wins() {
    let config = Config {
        turbocharge_max_added_mass_kg: Some(0.3),
        pressure_ceiling_psi: Some(900.0),
        launch_mass_max_kg: 20.0,
        ..Config::default()
    };
    let ctx = Context {
        reset_generation: 1,
        qualification_generation: 0,
        configuration: [0; 32],
    };
    let mass = Some(Sample {
        value: 10.0,
        at_ms: 100,
    });
    let input = Inputs {
        now_ms: 100,
        pressure: Some(Sample {
            value: 100.0,
            at_ms: 100,
        }),
        valves: [None; 5],
        prelaunch: true,
        interlock: true,
    };
    let (mut controller, _) = Controller::start(&config, 10.0, 745.0, input, mass, ctx).unwrap();
    let hazardous = Inputs {
        pressure: Some(Sample {
            value: 900.0,
            at_ms: 100,
        }),
        ..input
    };
    assert!(controller.tick(hazardous, mass, ctx).severe_pressure);
    let (mut controller, _) = Controller::start(&config, 10.0, 745.0, input, mass, ctx).unwrap();
    assert!(
        controller.tick(hazardous, None, ctx).severe_pressure,
        "missing mass cannot mask fresh overpressure"
    );
    let (mut controller, _) = Controller::start(&config, 10.0, 745.0, input, mass, ctx).unwrap();
    let update = controller.tick(
        Inputs {
            prelaunch: false,
            ..hazardous
        },
        mass,
        ctx,
    );
    assert!(!update.severe_pressure);
    assert!(update.effects.valves.is_empty());
}
