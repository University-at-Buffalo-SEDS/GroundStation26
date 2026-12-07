//! The simulated rocket's fix gives the maps a steady course: none while it
//! rests (it must not spin on the pad), the drift bearing in flight, and the
//! last bearing once landed.

use super::position::{DRIFT_BEARING_DEG, WANDER_M, wander_m};
use super::*;

const SITE_LAT: f64 = 43.0012345;
const SITE_LON: f64 = -78.7865432;

fn sim_at_site() -> FlightSimState {
    crate::telemetry_schema::initialize().unwrap();
    let mut sim = FlightSimState::new();
    sim.move_origin(super::origin::SimOrigin {
        lat_deg: SITE_LAT,
        lon_deg: SITE_LON,
        alt_msl_m: Some(182.4),
    });
    sim
}

/// The RF fix's (lat, lon, vel_n, vel_e) at `now_ms`, from the wire bytes.
fn fix(sim: &mut FlightSimState, now_ms: u64) -> [f64; 4] {
    let packet = sim
        .next_sensor_packet(
            SimSensorSpec {
                dtype: crate::telemetry_schema::data_type("GPS_NAV"),
                sender: Board::RFBoard,
            },
            now_ms,
        )
        .unwrap()
        .expect("a GPS_NAV fix");
    let v: Vec<f64> = packet
        .payload()
        .chunks(4)
        .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())))
        .collect();
    [v[0], v[1], v[3], v[4]]
}

fn offset_m(a: [f64; 4], b: [f64; 4]) -> (f64, f64) {
    let north = (b[0] - a[0]) * 111_320.0;
    let east = (b[1] - a[1]) * 111_320.0 * a[0].to_radians().cos();
    (north, east)
}

/// The maps' rule (static/ground_map `rocketCourseDeg`, map-3d.js
/// `lastMovement`): the bearing of the last movement of at least `min_m`
/// metres within the last 64 fixes, or None (the glyph stays upright).
fn map_course_deg(track: &[[f64; 4]], min_m: f64) -> Option<f64> {
    let last = *track.last()?;
    let start = track.len().saturating_sub(64);
    track[start..track.len() - 1].iter().rev().find_map(|p| {
        let (n, e) = offset_m(*p, last);
        (n.hypot(e) >= min_m).then(|| e.atan2(n).to_degrees().rem_euclid(360.0))
    })
}

fn angle_between(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(360.0);
    d.min(360.0 - d)
}

#[test]
fn the_wander_is_bounded_and_slow() {
    let mut prev = wander_m(0);
    for ms in (100..3_600_000).step_by(100) {
        let w = wander_m(ms);
        assert!(w.iter().all(|c| c.abs() <= WANDER_M + 1e-9), "{w:?}");
        let step = (w[0] - prev[0]).hypot(w[1] - prev[1]);
        assert!(step < 0.01, "wander moved {step} m in 100 ms");
        prev = w;
    }
}

/// Ten minutes on the pad, one fix a second: the fixes stay within 1.5 m of
/// each other and neither map ever finds a movement to point along.
#[test]
fn a_resting_rocket_has_no_course() {
    let mut sim = sim_at_site();
    let mut track = Vec::new();
    for s in 0..600_u64 {
        let now_ms = 1_000 + s * 1_000;
        sim.update_physics(now_ms);
        let f = fix(&mut sim, now_ms);
        assert_eq!([f[2], f[3]], [0.0, 0.0], "no horizontal velocity at rest");
        track.push(f);
        for min_m in [3.0, 5.0] {
            assert_eq!(
                map_course_deg(&track, min_m),
                None,
                "a resting rocket turned at {s} s ({min_m} m rule)"
            );
        }
    }
    let spread = track
        .iter()
        .flat_map(|a| track.iter().map(move |b| offset_m(*a, *b)))
        .map(|(n, e)| n.hypot(e))
        .fold(0.0_f64, f64::max);
    assert!(spread < 1.5, "resting fixes spread {spread} m");
}

/// From Launch the rocket drifts along the drift bearing: the maps' course
/// stays on it through the flight and holds after landing.
#[test]
fn a_flying_rocket_holds_its_course() {
    let mut sim = sim_at_site();
    let launch_ms = 10_000;
    sim.launch_time_ms = Some(launch_ms);
    let mut track = Vec::new();
    let mut courses = Vec::new();
    let mut landed_course = None;
    let mut now_ms = launch_ms;
    while now_ms < launch_ms + 240_000 {
        now_ms += 100;
        sim.update_physics(now_ms);
        if now_ms % 1_000 != 0 {
            continue;
        }
        track.push(fix(&mut sim, now_ms));
        let Some(course) = map_course_deg(&track, 3.0) else {
            continue;
        };
        if sim.drifting() {
            courses.push(course);
        } else if let Some(first) = landed_course {
            // Only the slow wander moves the landed fix.
            assert!(
                angle_between(course, first) < 20.0,
                "the landed rocket turned from {first} to {course}"
            );
        } else {
            landed_course = Some(course);
        }
    }
    assert!(!sim.drifting(), "the flight landed: {:?}", sim.flight_state);
    assert!(
        courses.len() > 30,
        "a course through the flight: {courses:?}"
    );
    for course in &courses {
        assert!(
            angle_between(*course, f64::from(DRIFT_BEARING_DEG)) < 30.0,
            "course {course} off the drift bearing {DRIFT_BEARING_DEG}: {courses:?}"
        );
    }
    let landed = landed_course.expect("a course after landing");
    assert!(angle_between(landed, f64::from(DRIFT_BEARING_DEG)) < 30.0);
}
