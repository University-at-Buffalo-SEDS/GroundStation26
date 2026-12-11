use super::*;

fn about_x(deg: f64) -> [f64; 4] {
    let h = deg.to_radians() / 2.0;
    [h.cos(), h.sin(), 0.0, 0.0]
}

fn about_z(deg: f64) -> [f64; 4] {
    let h = deg.to_radians() / 2.0;
    [h.cos(), 0.0, 0.0, h.sin()]
}

fn near(a: f64, b: f64, tol: f64) -> bool {
    let d = (a - b).rem_euclid(360.0);
    d.min(360.0 - d) <= tol
}

#[test]
fn an_upright_fc_points_along_the_reference_bearing() {
    for reference in [0.0, 37.5, 90.0, 271.0] {
        let a = from_fc_quaternion([1.0, 0.0, 0.0, 0.0], reference).unwrap();
        assert!(a.tilt_deg.abs() < 1e-9, "upright: {a:?}");
        assert!(near(a.heading_deg, reference, 1e-9), "{reference}: {a:?}");
        assert!(a.q_enu[0] >= 0.0);
        let norm: f64 = a.q_enu.iter().map(|v| v * v).sum();
        assert!((norm - 1.0).abs() < 1e-12);
    }
}

#[test]
fn a_leaning_rocket_points_where_its_nose_leans() {
    // Navigation +X north, +Y west: a turn about +X tips the nose towards
    // -Y, east.
    let a = from_fc_quaternion(about_x(10.0), 0.0).unwrap();
    assert!((a.tilt_deg - 10.0).abs() < 1e-9);
    assert!(near(a.heading_deg, 90.0, 1e-9), "{a:?}");
    // The FC's +X facing east (reference 90): the same lean is south.
    let a = from_fc_quaternion(about_x(10.0), 90.0).unwrap();
    assert!(near(a.heading_deg, 180.0, 1e-9), "{a:?}");
    // Rolling about the nose does not move a leaning rocket's heading.
    let rolled = mul(about_x(10.0), about_z(73.0));
    let a = from_fc_quaternion(rolled, 0.0).unwrap();
    assert!(near(a.heading_deg, 90.0, 1e-9), "{a:?}");
}

#[test]
fn the_heading_turns_smoothly_from_the_roll_reference_to_the_lean() {
    // Body +X north, leaning west: 0° below 1° of tilt, 270° from 3° on,
    // and never a jump of more than a few degrees per 0.05° in between.
    let mut last = None;
    let mut tilt = 0.0;
    while tilt <= 4.0 {
        let a = from_fc_quaternion(about_x(-tilt), 0.0).unwrap();
        if tilt <= LEAN_FROM_DEG {
            assert!(near(a.heading_deg, 0.0, 1e-6), "{tilt}: {a:?}");
        }
        if tilt >= LEAN_FULL_DEG {
            assert!(near(a.heading_deg, 270.0, 1e-6), "{tilt}: {a:?}");
        }
        if let Some(previous) = last {
            assert!(
                near(a.heading_deg, previous, 6.0),
                "{tilt}: {previous} -> {a:?}"
            );
        }
        last = Some(a.heading_deg);
        tilt += 0.05;
    }
}

#[test]
fn a_quaternion_sign_flip_is_the_same_attitude() {
    let q = mul(about_z(40.0), about_x(5.0));
    let a = from_fc_quaternion(q, 12.0).unwrap();
    let b = from_fc_quaternion(q.map(|v| -v), 12.0).unwrap();
    assert_eq!(a, b);
    // Unnormalised input is normalised.
    let c = from_fc_quaternion(q.map(|v| v * 3.0), 12.0).unwrap();
    assert!(near(a.heading_deg, c.heading_deg, 1e-9) && (a.tilt_deg - c.tilt_deg).abs() < 1e-9);
}

#[test]
fn no_attitude_from_a_bad_quaternion() {
    assert!(from_fc_quaternion([0.0; 4], 0.0).is_none());
    assert!(from_fc_quaternion([f64::NAN, 0.0, 0.0, 0.0], 0.0).is_none());
    assert!(from_fc_quaternion([1.0, 0.0, 0.0, 0.0], f64::INFINITY).is_none());
    assert!(from_ascent_state(&[Some(1.0), None, Some(0.0), Some(0.0)]).is_none());
}

#[test]
fn the_row_carries_the_enu_quaternion_heading_and_tilt() {
    crate::station_parameters::reset_for_test();
    let a = from_ascent_state(&[
        Some(1.0),
        Some(0.0),
        Some(0.0),
        Some(0.0),
        Some(5.0),
        Some(0.0),
    ])
    .unwrap();
    let values = a.values();
    assert_eq!(values.len(), 6);
    // Default reference 0: body +X north, upright.
    assert!(near(f64::from(values[4].unwrap()), 0.0, 1e-4));
    assert!(f64::from(values[5].unwrap()).abs() < 1e-4);
}

#[test]
fn gps_course_needs_gps_nav_velocity_and_speed() {
    let row = |n: f32, e: f32| {
        vec![
            Some(42.0),
            Some(-78.0),
            Some(200.0),
            Some(n),
            Some(e),
            Some(0.0),
        ]
    };
    assert!(near(
        gps_course_deg("GPS_NAV", &row(0.0, 5.0)).unwrap(),
        90.0,
        1e-9
    ));
    assert!(near(
        gps_course_deg("GPS_NAV", &row(-3.0, 0.0)).unwrap(),
        180.0,
        1e-9
    ));
    assert!(gps_course_deg("GPS_NAV", &row(0.3, 0.3)).is_none());
    assert!(gps_course_deg("GPS_DATA", &row(0.0, 5.0)).is_none());
}

#[test]
fn the_watch_heading_prefers_the_attitude_over_the_gps_course() {
    *latest() = Latest::default();
    assert_eq!(rocket_heading(0), None);
    let gps = vec![
        Some(42.0),
        Some(-78.0),
        Some(200.0),
        Some(0.0),
        Some(5.0),
        Some(0.0),
    ];
    assert!(observe("GPS_NAV", &gps, 1_000).is_none());
    assert_eq!(rocket_heading(2_000).map(|(_, s)| s), Some("gps_course"));
    assert_eq!(rocket_heading(1_000 + GPS_COURSE_MAX_AGE_MS + 1), None);
    crate::station_parameters::reset_for_test();
    let a = observe(
        SOURCE_DATA_TYPE,
        &[Some(1.0), Some(0.0), Some(0.0), Some(0.0)],
        3_000,
    )
    .unwrap();
    let (deg, source) = rocket_heading(3_000).unwrap();
    assert_eq!(source, "attitude");
    assert!(near(deg, a.heading_deg, 1e-9));
    // Still the attitude long after (a rocket on the pad keeps its attitude).
    assert_eq!(rocket_heading(10_000_000).map(|(_, s)| s), Some("attitude"));
    *latest() = Latest::default();
}
