//! The simulated FC's attitude quaternion (`ASCENT_STATE` values 0..3), in
//! the FC's convention (crate::vehicle_attitude): body to navigation frame,
//! navigation z up, navigation +X the FC's +X when it calibrated (true north
//! with the station's default heading reference), the nose along body +Z.
//!
//! It used to be `[1, roll_rate, pitch_rate, yaw_rate]` scaled, fresh random
//! numbers every report in flight: not a rotation (never unit length) and
//! jittering. Now it is a real attitude with no noise:
//!
//! - on the pad the rocket stands on its rail, `RAIL_TILT_DEG` off vertical
//!   leaning downrange (`DRIFT_BEARING_DEG`), the same every report: upright,
//!   never flipping or turning;
//! - from Launch it pitches over downrange, `PITCH_OVER_DEG` more by apogee,
//!   and rolls slowly about its nose (`ROLL_DPS`); from apogee on it keeps
//!   the attitude it had there (the real FC's ascent filter stops reporting).
//!   The IMU's gyro rates follow it (`body_rates_dps`) instead of fresh
//!   random rates every step.

use super::position::DRIFT_BEARING_DEG;

/// The rail's lean from vertical (degrees).
pub(super) const RAIL_TILT_DEG: f32 = 3.0;
/// Extra lean by apogee (degrees).
pub(super) const PITCH_OVER_DEG: f32 = 22.0;
/// Roll rate about the nose in flight (degrees per second).
pub(super) const ROLL_DPS: f32 = 20.0;
/// Seconds from Launch to apogee in the simulated profile (physics.rs).
pub(super) const APOGEE_S: f32 = 43.0;

fn mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [aw, ax, ay, az] = a;
    let [bw, bx, by, bz] = b;
    [
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    ]
}

fn about_y(deg: f32) -> [f32; 4] {
    let h = deg.to_radians() / 2.0;
    [h.cos(), 0.0, h.sin(), 0.0]
}

fn about_z(deg: f32) -> [f32; 4] {
    let h = deg.to_radians() / 2.0;
    [h.cos(), 0.0, 0.0, h.sin()]
}

/// The gyro rates (degrees per second about body x, y, z) of that attitude
/// at `since_launch_s`: the pitch-over about a lateral axis, the roll about
/// the nose (body z); none from apogee on.
pub(super) fn body_rates_dps(since_launch_s: f32) -> [f32; 3] {
    if !(0.0..APOGEE_S).contains(&since_launch_s) {
        return [0.0, 0.0, 0.0];
    }
    let pitch = 2.0 * PITCH_OVER_DEG * since_launch_s / (APOGEE_S * APOGEE_S);
    [0.0, pitch, ROLL_DPS]
}

/// The attitude `[w, x, y, z]` at `since_launch_s` (None: on the pad).
pub(super) fn ascent_attitude_q(since_launch_s: Option<f32>) -> [f32; 4] {
    let t = since_launch_s.unwrap_or(0.0).clamp(0.0, APOGEE_S);
    let tilt = RAIL_TILT_DEG + PITCH_OVER_DEG * (t / APOGEE_S).powi(2);
    let roll = ROLL_DPS * t;
    // Navigation +X north, +Y west: the downrange bearing is -bearing
    // counter-clockwise from +X. Tilt the nose towards it (a turn about +Y
    // tips +Z towards +X), then roll about the nose.
    let towards = -DRIFT_BEARING_DEG;
    let q = mul(
        mul(about_z(towards), about_y(tilt)),
        about_z(roll - towards),
    );
    let n = q.iter().map(|v| v * v).sum::<f32>().sqrt();
    q.map(|v| v / n)
}
