//! The simulated FC's attitude: a resting rocket stands still and upright on
//! its rail (no flip, no tumble, no turn), and a flying one pitches over
//! downrange smoothly; the station's derived heading (crate::vehicle_attitude)
//! follows the downrange bearing throughout.

use super::attitude::{PITCH_OVER_DEG, RAIL_TILT_DEG};
use super::position::DRIFT_BEARING_DEG;
use super::*;

fn sim() -> FlightSimState {
    crate::telemetry_schema::initialize().unwrap();
    FlightSimState::new()
}

/// The ASCENT_STATE values at `now_ms`, from the wire bytes.
fn ascent_state(sim: &mut FlightSimState, now_ms: u64) -> Vec<Option<f32>> {
    let packet = sim
        .next_sensor_packet(
            SimSensorSpec {
                dtype: crate::telemetry_schema::data_type("ASCENT_STATE"),
                sender: Board::FlightComputer,
            },
            now_ms,
        )
        .unwrap()
        .expect("an ASCENT_STATE report");
    packet
        .payload()
        .chunks(4)
        .map(|b| Some(f32::from_le_bytes(b.try_into().unwrap())))
        .collect()
}

fn attitude(values: &[Option<f32>]) -> crate::vehicle_attitude::Attitude {
    crate::vehicle_attitude::from_fc_quaternion(
        [0, 1, 2, 3].map(|i| f64::from(values[i].unwrap())),
        0.0,
    )
    .expect("a usable quaternion")
}

fn angle_between(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(360.0);
    d.min(360.0 - d)
}

fn unit_length(values: &[Option<f32>]) -> bool {
    let n: f32 = values[..4].iter().map(|v| v.unwrap().powi(2)).sum();
    (n - 1.0).abs() < 1e-5
}

/// Ten minutes on the pad: every report is the same unit quaternion, nose up
/// within the rail's lean, the heading steady downrange.
#[test]
fn a_resting_rocket_keeps_a_constant_upright_attitude() {
    let mut sim = sim();
    let first = ascent_state(&mut sim, 1_000);
    assert!(unit_length(&first), "{first:?}");
    let a = attitude(&first);
    assert!(
        (a.tilt_deg - f64::from(RAIL_TILT_DEG)).abs() < 0.01,
        "{a:?}"
    );
    assert!(
        angle_between(a.heading_deg, f64::from(DRIFT_BEARING_DEG)) < 0.01,
        "{a:?}"
    );
    for s in 1..600_u64 {
        let now_ms = 1_000 + s * 1_000;
        sim.update_physics(now_ms);
        let values = ascent_state(&mut sim, now_ms);
        assert_eq!(
            values[..4],
            first[..4],
            "the resting attitude moved at {s} s"
        );
    }
}

/// Through the climb the nose stays up and leans further downrange, a little
/// at a time, and the heading never leaves the downrange bearing (the roll
/// about the nose does not turn it).
#[test]
fn a_flying_rocket_pitches_over_smoothly_downrange() {
    let mut sim = sim();
    let launch_ms = 10_000;
    sim.launch_time_ms = Some(launch_ms);
    let mut last_tilt = f64::from(RAIL_TILT_DEG) - 1e-6;
    let mut now_ms = launch_ms;
    while now_ms < launch_ms + 60_000 {
        now_ms += 100;
        sim.update_physics(now_ms);
        let values = ascent_state(&mut sim, now_ms);
        assert!(unit_length(&values), "{values:?}");
        let a = attitude(&values);
        assert!(
            a.tilt_deg + 1e-3 >= last_tilt,
            "the lean went back at {now_ms}: {a:?}"
        );
        assert!(
            a.tilt_deg - last_tilt < 0.2,
            "a jump in lean at {now_ms}: {a:?}"
        );
        assert!(
            a.tilt_deg <= f64::from(RAIL_TILT_DEG + PITCH_OVER_DEG) + 1e-3,
            "never past the pitch-over: {a:?}"
        );
        assert!(
            angle_between(a.heading_deg, f64::from(DRIFT_BEARING_DEG)) < 0.05,
            "heading off downrange at {now_ms}: {a:?}"
        );
        last_tilt = a.tilt_deg;
    }
}

fn imu(sim: &mut FlightSimState, now_ms: u64) -> Vec<f32> {
    let packet = sim
        .next_sensor_packet(
            SimSensorSpec {
                dtype: crate::telemetry_schema::data_type("IMU_DATA"),
                sender: Board::FlightComputer,
            },
            now_ms,
        )
        .unwrap()
        .expect("an IMU report");
    packet
        .payload()
        .chunks(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect()
}

/// The IMU agrees: at rest +1 g on the nose axis and only a small gyro bias
/// (no tumbling rates); in flight the gyro shows the slow roll about the
/// nose the attitude has, not fresh random rates every report.
#[test]
fn the_imu_matches_the_attitude() {
    let mut sim = sim();
    for s in 0..60_u64 {
        let now_ms = 1_000 + s * 1_000;
        sim.update_physics(now_ms);
        let v = imu(&mut sim, now_ms);
        assert!((v[2] - 9.80665).abs() < 0.3, "at rest az {v:?}");
        assert!(v[3..].iter().all(|r| r.abs() < 1.0), "at rest gyro {v:?}");
    }
    let launch_ms = 100_000;
    sim.launch_time_ms = Some(launch_ms);
    for step in 1..300_u64 {
        let now_ms = launch_ms + step * 100;
        sim.update_physics(now_ms);
        let v = imu(&mut sim, now_ms);
        assert!(
            (v[5] - super::attitude::ROLL_DPS).abs() < 0.5,
            "roll rate {v:?}"
        );
        assert!(v[3].abs() < 0.2 && v[4].abs() < 2.0, "lateral rates {v:?}");
    }
}
