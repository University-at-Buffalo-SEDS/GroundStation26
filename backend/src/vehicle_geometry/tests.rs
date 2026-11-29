use super::*;

fn near(a: f64, b: f64, tol: f64, what: &str) {
    assert!((a - b).abs() <= tol, "{what}: {a} vs {b}");
}

/// The key numbers straight from SWEET_V6.ork (OpenRocket 24.12).
#[test]
fn sweet_v6_geometry_matches_the_ork() {
    let g = generate(DEFAULT_ORK, "default", DEFAULT_ORK_NAME).unwrap();
    assert_eq!((g.schema.as_str(), g.version), (SCHEMA, VERSION));
    assert_eq!(g.source.rocket, "SWEET_V6");
    // Sum of the outer components: nose 0.5334 + tubes and transitions.
    let sum = 0.5334
        + 0.3857625
        + 0.5588
        + 0.57785
        + 0.6969125
        + 0.00254
        + 0.8128
        + 0.00254
        + 0.66675
        + 0.149225;
    near(g.length_m, sum, 1e-4, "length");
    near(g.length_m / 0.3048, 14.4, 0.05, "about 15 ft");
    near(g.diameter_m, 2.0 * 0.078232, 1e-5, "6.16 in body");
    let n = g.nose.as_ref().unwrap();
    assert_eq!(n.shape, "haack");
    near(n.length_m, 0.5334, 1e-9, "nose length");
    near(n.shoulder_length_m, 0.0508, 1e-9, "nose shoulder");
    assert_eq!(g.fins.len(), 1);
    let f = &g.fins[0];
    assert_eq!(f.count, 3);
    near(f.span_m, 0.174625, 1e-9, "fin span");
    near(f.root_chord_m, 0.250825, 1e-6, "root chord");
    near(f.tip_chord_m, 0.1381125, 1e-6, "tip chord");
    near(f.sweep_m, 0.08255, 1e-9, "sweep");
    near(f.thickness_m, 0.006604, 1e-9, "fin thickness");
    // Bottom of the lower body tube, 25.4 mm up, root chord ahead of that.
    let lbt = g
        .sections
        .iter()
        .find(|s| s.name == "Lower Body Tube")
        .unwrap();
    near(f.x_m, lbt.x1_m - 0.0254 - 0.250825, 1e-6, "fin position");
    assert_eq!(lbt.role, "motor");
    let ox = g
        .sections
        .iter()
        .find(|s| s.name == "Oxidizer Tank")
        .unwrap();
    assert_eq!(ox.role, "tank");
    near(ox.x1_m - ox.x0_m, 0.8128, 1e-9, "ox tank length");
    near(ox.r0_m, 0.0762, 1e-9, "ox tank radius");
    assert!(
        g.tanks
            .iter()
            .any(|t| t.name == "Oxidizer Tank" && t.external)
    );
    let cc = g
        .internals
        .iter()
        .find(|i| i.name == "Combustion Chamber")
        .unwrap();
    assert_eq!(cc.role, "motor_mount");
    near(cc.x1_m - cc.x0_m, 0.720725, 1e-9, "chamber length");
    near(cc.outer_radius_m, 0.0507, 1e-9, "chamber radius");
    near(cc.x1_m, g.length_m, 1e-3, "the chamber ends at the tail");
    let m = g.motor.as_ref().unwrap();
    assert_eq!(m.designation.as_deref(), Some("Midland"));
    near(m.diameter_m, 0.101, 1e-9, "motor diameter");
    near(m.length_m, 1.73, 1e-9, "motor length");
    // Both chutes pack at the aft end of the recovery tube and leave through its aft joint.
    let rt = g
        .sections
        .iter()
        .find(|s| s.name == "Recovery Tube")
        .unwrap();
    assert_eq!(rt.role, "recovery");
    assert_eq!(g.separations.len(), 1);
    near(g.separations[0].x_m, rt.x1_m, 1e-9, "separation");
    let drogue = g.recovery.iter().find(|r| r.role == "drogue").unwrap();
    let main = g.recovery.iter().find(|r| r.role == "main").unwrap();
    assert_eq!(drogue.name, "Reefed Parachute");
    near(drogue.diameter_m, 1.778, 1e-9, "reefed canopy");
    near(main.diameter_m, 3.556, 1e-9, "main canopy");
    near(
        main.deploy_altitude_m.unwrap(),
        457.2,
        1e-6,
        "main altitude",
    );
    assert_eq!(g.rail_guides.len(), 2);
    // The stage CG override (2.667 m) and a stable CP behind it.
    near(g.cg_m.unwrap(), 2.667, 1e-3, "CG override");
    assert!(g.cp_m.unwrap() > g.cg_m.unwrap());
    assert_eq!(
        g.sections
            .iter()
            .filter(|s| s.color.as_deref() == Some("#0000ff"))
            .count(),
        5
    );
    assert_eq!(g.sections.last().unwrap().role, "boattail");
    // The profile starts at the tip and ends at the boattail's aft radius.
    assert_eq!(g.profile[0], [0.0, 0.0]);
    near(
        g.profile.last().unwrap()[0],
        g.length_m,
        1e-5,
        "profile end",
    );
    near(
        g.profile.last().unwrap()[1],
        0.053975,
        1e-5,
        "boattail aft radius",
    );
    near(g.span_m, 2.0 * (0.078232 + 0.174625), 1e-5, "span");
    for name in [
        "stage-1",
        "nose",
        "airframe-upper",
        "airframe-join",
        "airframe-lower",
        "engine",
        "gimbal-pivot",
        "motor-flame",
        "fin-pivot-0",
        "fin-pivot-2",
        "drogue-parachute",
        "main-parachute",
    ] {
        assert!(g.parts.iter().any(|p| p.name == name), "{name}");
    }
    assert!(g.svg.body.starts_with("M0 0L"));
}

#[test]
fn haack_and_ogive_shapes_end_at_the_base_radius() {
    for (shape, p) in [
        ("haack", 0.0),
        ("haack", 1.0 / 3.0),
        ("ogive", 1.0),
        ("ogive", 0.5),
        ("ellipsoid", 0.0),
        ("power", 0.5),
        ("parabolic", 1.0),
        ("conical", 0.0),
    ] {
        near(shape_radius(shape, p, 0.0, 0.08, 0.5), 0.0, 1e-9, shape);
        near(shape_radius(shape, p, 0.5, 0.08, 0.5), 0.08, 1e-6, shape);
        assert!(shape_radius(shape, p, 0.25, 0.08, 0.5) > 0.0);
    }
    // A clipped transition still meets both radii.
    near(
        transition_radius("haack", 0.0, true, 0.0, 0.15, 0.078, 0.054),
        0.078,
        1e-6,
        "fore",
    );
    near(
        transition_radius("haack", 0.0, true, 0.15, 0.15, 0.078, 0.054),
        0.054,
        1e-6,
        "aft",
    );
}

#[test]
fn bad_files_are_refused() {
    assert!(generate(b"<notrocket/>", "import", "x.ork").is_err());
    assert!(
        generate(
            b"<openrocket><rocket><subcomponents></subcomponents></rocket></openrocket>",
            "import",
            "x.ork"
        )
        .is_err()
    );
}
