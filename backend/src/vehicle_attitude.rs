//! The vehicle's attitude and heading from the Flight Computer's attitude
//! estimate (docs/vehicle-attitude.md).
//!
//! The FC reports its ascent filter's quaternion in `ASCENT_STATE` values
//! 0..3 (w, x, y, z; FlightComputer26 `kalman.c`): body to navigation frame,
//! the navigation frame's z up (the accelerometer reads +1 g on z on the
//! pad), the nose along body +Z. The FC has no magnetometer: it starts its
//! yaw at 0 when it calibrates, so its navigation +X is wherever its body +X
//! pointed (levelled) then. The station parameter
//! `fc_heading_reference_deg` is that direction's compass bearing; with it
//! the station turns the quaternion into east-north-up.
//!
//! Each `ASCENT_STATE` gives one derived `VEHICLE_ATTITUDE` row (the same
//! sender): `[w, x, y, z, heading_deg, tilt_deg]`, the quaternion body to
//! ENU (x east, y north, z up), the heading as a compass bearing and the
//! nose's tilt from vertical. The heading is where the nose leans; a rocket
//! standing within a degree or so of vertical has no lean to speak of, so
//! there it is the bearing of the body +X axis, blended smoothly between
//! 1° and 3° of tilt so it never jumps. It depends on no speed or GPS
//! movement: a rocket at rest on the rail has a steady heading.
//!
//! The maps (2D glyph, 3D marker) and the watches show this heading; only
//! without any attitude do they fall back to the GPS course
//! ([`rocket_heading`] for the watch: GPS_NAV's ground velocity).
use std::sync::Mutex;

/// The derived row's data type.
pub const DATA_TYPE: &str = "VEHICLE_ATTITUDE";
/// The FC's attitude row.
pub const SOURCE_DATA_TYPE: &str = "ASCENT_STATE";
/// Below this tilt (degrees) the heading is the body +X bearing alone.
pub const LEAN_FROM_DEG: f64 = 1.0;
/// From this tilt on, the heading is the nose's lean alone.
pub const LEAN_FULL_DEG: f64 = 3.0;
/// The GPS course fallback needs at least this ground speed (m/s).
pub const GPS_COURSE_MIN_SPEED_MPS: f64 = 1.0;
/// A GPS course older than this (ms) is no course.
pub const GPS_COURSE_MAX_AGE_MS: i64 = 10_000;

/// One attitude: the ENU quaternion, the compass heading and the tilt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Attitude {
    /// Body to ENU, `[w, x, y, z]`, unit length.
    pub q_enu: [f64; 4],
    /// Compass bearing (0..360, clockwise from true north).
    pub heading_deg: f64,
    /// The nose's angle from vertical (0 upright, 180 nose down).
    pub tilt_deg: f64,
}

impl Attitude {
    pub fn values(&self) -> Vec<Option<f32>> {
        let [w, x, y, z] = self.q_enu;
        [w, x, y, z, self.heading_deg, self.tilt_deg]
            .iter()
            .map(|v| Some(*v as f32))
            .collect()
    }
}

fn mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let [aw, ax, ay, az] = a;
    let [bw, bx, by, bz] = b;
    [
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    ]
}

fn bearing_deg(east: f64, north: f64) -> f64 {
    east.atan2(north).to_degrees().rem_euclid(360.0)
}

/// The attitude from the FC's quaternion (`[w, x, y, z]`, navigation frame)
/// and the compass bearing of the FC's navigation +X. None for a quaternion
/// that is not a number or has no length.
pub fn from_fc_quaternion(q: [f64; 4], reference_bearing_deg: f64) -> Option<Attitude> {
    let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    if !norm.is_finite() || norm < 1e-6 || !reference_bearing_deg.is_finite() {
        return None;
    }
    let q = q.map(|v| v / norm);
    // Navigation +X at the reference bearing; ENU +X (east) at 90°: turn
    // about up by (90 - reference) degrees, counter-clockwise from above.
    let half = (90.0 - reference_bearing_deg).to_radians() / 2.0;
    let mut q_enu = mul([half.cos(), 0.0, 0.0, half.sin()], q);
    // One rotation, two quaternions: keep w >= 0 so the rows do not flip sign.
    if q_enu[0] < 0.0 {
        q_enu = q_enu.map(|v| -v);
    }
    let [w, x, y, z] = q_enu;
    // Body +Z (the nose) and body +X in ENU: the rotation matrix's third and
    // first columns.
    let nose = [
        2.0 * (x * z + w * y),
        2.0 * (y * z - w * x),
        1.0 - 2.0 * (x * x + y * y),
    ];
    let body_x = [
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y + w * z),
        2.0 * (x * z - w * y),
    ];
    let tilt_deg = nose[2].clamp(-1.0, 1.0).acos().to_degrees();
    let unit = |v: [f64; 3]| {
        let h = v[0].hypot(v[1]);
        if h > 1e-9 {
            [v[0] / h, v[1] / h]
        } else {
            [0.0, 0.0]
        }
    };
    let t = ((tilt_deg - LEAN_FROM_DEG) / (LEAN_FULL_DEG - LEAN_FROM_DEG)).clamp(0.0, 1.0);
    let lean_weight = t * t * (3.0 - 2.0 * t);
    let lean = unit(nose);
    let roll_ref = unit(body_x);
    let east = lean_weight * lean[0] + (1.0 - lean_weight) * roll_ref[0];
    let north = lean_weight * lean[1] + (1.0 - lean_weight) * roll_ref[1];
    let heading_deg = if east.hypot(north) > 1e-9 {
        bearing_deg(east, north)
    } else {
        // Blend cancelled out (lean opposite the reference axis mid-way): the lean.
        bearing_deg(lean[0], lean[1])
    };
    Some(Attitude {
        q_enu,
        heading_deg,
        tilt_deg,
    })
}

/// The attitude from an `ASCENT_STATE` row's values with the station's
/// current heading reference.
pub fn from_ascent_state(values: &[Option<f32>]) -> Option<Attitude> {
    let q = [0, 1, 2, 3].map(|i| values.get(i).copied().flatten().map(f64::from));
    let q = [q[0]?, q[1]?, q[2]?, q[3]?];
    let reference = crate::station_parameters::current()
        .get(crate::station_parameters::FC_HEADING_REFERENCE_DEG);
    from_fc_quaternion(q, reference)
}

/// The course over ground (compass degrees) from a GPS_NAV row's NED
/// velocity (values 3, 4: north, east), when it moves fast enough.
pub fn gps_course_deg(data_type: &str, values: &[Option<f32>]) -> Option<f64> {
    if data_type != "GPS_NAV" {
        return None;
    }
    let north = f64::from(values.get(3).copied().flatten()?);
    let east = f64::from(values.get(4).copied().flatten()?);
    (north.is_finite() && east.is_finite() && north.hypot(east) >= GPS_COURSE_MIN_SPEED_MPS)
        .then(|| bearing_deg(east, north))
}

#[derive(Default)]
struct Latest {
    attitude: Option<(f64, i64)>,
    gps_course: Option<(f64, i64)>,
}

// Tests keep their own per thread (packets other tests feed never reach it).
#[cfg(not(test))]
static LATEST: Mutex<Latest> = Mutex::new(Latest {
    attitude: None,
    gps_course: None,
});
#[cfg(test)]
thread_local! {
    static LATEST_CELL: &'static Mutex<Latest> = Box::leak(Box::new(Mutex::new(Latest::default())));
}

fn latest() -> std::sync::MutexGuard<'static, Latest> {
    #[cfg(not(test))]
    let cell: &'static Mutex<Latest> = &LATEST;
    #[cfg(test)]
    let cell: &'static Mutex<Latest> = LATEST_CELL.with(|c| *c);
    cell.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes a live row: the newest attitude heading and GPS course (for the
/// watch). Returns the attitude for an `ASCENT_STATE` row.
pub fn observe(data_type: &str, values: &[Option<f32>], ts_ms: i64) -> Option<Attitude> {
    if data_type == SOURCE_DATA_TYPE {
        let attitude = from_ascent_state(values)?;
        latest().attitude = Some((attitude.heading_deg, ts_ms));
        return Some(attitude);
    }
    if let Some(course) = gps_course_deg(data_type, values) {
        latest().gps_course = Some((course, ts_ms));
    }
    None
}

/// The rocket's heading for the watch: the attitude's whenever the FC has
/// reported one, else a fresh GPS course; with its source (`attitude` or
/// `gps_course`).
pub fn rocket_heading(now_ms: i64) -> Option<(f64, &'static str)> {
    let latest = latest();
    if let Some((deg, _)) = latest.attitude {
        return Some((deg, "attitude"));
    }
    latest
        .gps_course
        .filter(|(_, at)| now_ms.saturating_sub(*at) <= GPS_COURSE_MAX_AGE_MS)
        .map(|(deg, _)| (deg, "gps_course"))
}

#[cfg(test)]
mod tests;
