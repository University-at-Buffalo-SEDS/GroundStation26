//! Rocket GPS layouts shared by the station's producers and consumers.
//!
//! - `GPS_DATA` (type id 100, unchanged): 3 x f32 lat, lon, alt. The FC sends
//!   it in Recovery (filtered position, altitude above the launch site). RF
//!   boards before `GPS_NAV` sent it too (receiver MSL), so old recordings,
//!   SD logs and database rows carry RF `GPS_DATA`.
//! - `GPS_NAV` (automatic id): the RF board's fix, 11 x f32: lat_deg, lon_deg,
//!   alt_msl_m, vel_n, vel_e, vel_d (m/s, NED, down positive), h_acc_m,
//!   v_acc_m, s_acc_m_s (-1 = unknown; velocities valid only when
//!   s_acc >= 0), fix_type (0 none, 2 2D, 3 3D, 4 GNSS+DR), num_sv.
//!
//! Both are rocket fixes ([`is_rocket_gps_type`]); readers decode either with
//! [`GpsFix::from_values`], which reports the `GPS_NAV`-only fields as
//! unknown (`None`) for a 3-value row.

/// Type name of the RF board's navigation fix.
pub const GPS_NAV: &str = "GPS_NAV";
/// Type name of the 3-value position fix (FC, and RF before `GPS_NAV`).
pub const GPS_DATA: &str = "GPS_DATA";
/// Element count of a `GPS_NAV` payload.
pub const GPS_NAV_LEN: usize = 11;
/// Element count of a `GPS_DATA` payload (lat, lon, alt).
pub const GPS_DATA_LEN: usize = 3;

/// A rocket GPS fix row: `GPS_DATA` (FC, or RF in old recordings) or
/// `GPS_NAV` (RF).
pub fn is_rocket_gps_type(data_type: &str) -> bool {
    data_type == GPS_DATA || data_type == GPS_NAV
}

pub const IDX_VEL_N: usize = 3;
pub const IDX_VEL_E: usize = 4;
pub const IDX_VEL_D: usize = 5;
pub const IDX_H_ACC: usize = 6;
pub const IDX_V_ACC: usize = 7;
pub const IDX_S_ACC: usize = 8;
pub const IDX_FIX_TYPE: usize = 9;
pub const IDX_NUM_SV: usize = 10;

/// One decoded rocket fix (`GPS_DATA` or `GPS_NAV`). Every `GPS_NAV`-only
/// field is `None` for a 3-value row or when the sender reported it unknown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpsFix {
    pub lat_deg: Option<f32>,
    pub lon_deg: Option<f32>,
    pub alt_m: Option<f32>,
    /// North, east, down (m/s); only present when s_acc >= 0.
    pub vel_ned: Option<[f32; 3]>,
    pub h_acc_m: Option<f32>,
    pub v_acc_m: Option<f32>,
    pub s_acc_m_s: Option<f32>,
    pub fix_type: Option<u8>,
    pub num_sv: Option<u8>,
}

impl GpsFix {
    /// Decode a stored or live value vector (`None` = NaN/missing). Accepts
    /// the 3-value `GPS_DATA` and the 11-value `GPS_NAV` layout; missing
    /// fields are `None`.
    pub fn from_values(values: &[Option<f32>]) -> Self {
        let at = |i: usize| values.get(i).copied().flatten().filter(|v| v.is_finite());
        // -1 (or any negative) marks an unknown accuracy.
        let acc = |i: usize| at(i).filter(|v| *v >= 0.0);
        let s_acc = acc(IDX_S_ACC);
        let vel_ned = match (s_acc, at(IDX_VEL_N), at(IDX_VEL_E), at(IDX_VEL_D)) {
            (Some(_), Some(n), Some(e), Some(d)) => Some([n, e, d]),
            _ => None,
        };
        let small = |i: usize| {
            at(i)
                .filter(|v| *v >= 0.0 && *v <= f32::from(u8::MAX))
                .map(|v| v.round() as u8)
        };
        Self {
            lat_deg: at(0),
            lon_deg: at(1),
            alt_m: at(2),
            vel_ned,
            h_acc_m: acc(IDX_H_ACC),
            v_acc_m: acc(IDX_V_ACC),
            s_acc_m_s: s_acc,
            fix_type: small(IDX_FIX_TYPE),
            num_sv: small(IDX_NUM_SV),
        }
    }

    /// Same as [`GpsFix::from_values`] for a plain `f32` slice.
    #[cfg(test)]
    pub fn from_f32(values: &[f32]) -> Self {
        let values: Vec<Option<f32>> = values.iter().map(|v| Some(*v)).collect();
        Self::from_values(&values)
    }

    /// The fix's latitude and longitude when they are a real position
    /// ([`crate::geo_valid::valid_lat_lon`]: not (0, 0), finite, in range).
    pub fn position(&self) -> Option<(f64, f64)> {
        crate::geo_valid::checked_lat_lon_f32(self.lat_deg, self.lon_deg)
    }

    /// False only when the sender positively reported no fix (fix_type 0/1).
    /// `GPS_DATA` rows (no fix_type) are treated as fixes, as before.
    pub fn has_fix(&self) -> bool {
        self.fix_type.is_none_or(|t| t >= 2)
    }

    /// False when the sender reported a 2D-only fix, whose altitude is not a
    /// solution. `GPS_DATA` rows keep their altitude.
    pub fn altitude_valid(&self) -> bool {
        self.fix_type.is_none_or(|t| t != 2)
    }
}

/// Build a `GPS_NAV` payload. Pass `None` for unknown accuracies (sent as -1) and
/// for velocity when it is not provided (sent as 0 with s_acc = -1).
#[allow(clippy::too_many_arguments)]
pub fn nav_values(
    lat_deg: f32,
    lon_deg: f32,
    alt_m: f32,
    vel_ned: Option<[f32; 3]>,
    h_acc_m: Option<f32>,
    v_acc_m: Option<f32>,
    s_acc_m_s: Option<f32>,
    fix_type: u8,
    num_sv: u8,
) -> [f32; GPS_NAV_LEN] {
    let [n, e, d] = vel_ned.unwrap_or([0.0; 3]);
    let s_acc = if vel_ned.is_some() {
        s_acc_m_s.unwrap_or(-1.0)
    } else {
        -1.0
    };
    [
        lat_deg,
        lon_deg,
        alt_m,
        n,
        e,
        d,
        h_acc_m.unwrap_or(-1.0),
        v_acc_m.unwrap_or(-1.0),
        s_acc,
        f32::from(fix_type),
        f32::from(num_sv),
    ]
}

/// A stationary `GPS_NAV` payload (simulators and test tools): 3D fix,
/// typical u-blox accuracies, zero velocity with a valid speed accuracy.
#[cfg(test)]
pub fn nav_position(lat_deg: f32, lon_deg: f32, alt_m: f32) -> [f32; GPS_NAV_LEN] {
    nav_values(
        lat_deg,
        lon_deg,
        alt_m,
        Some([0.0; 3]),
        Some(2.5),
        Some(4.0),
        Some(0.3),
        3,
        12,
    )
}

/// Little-endian payload bytes for a value array.
pub fn payload_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gps_data_three_values_decode_with_unknown_nav_fields() {
        let fix = GpsFix::from_values(&[Some(43.0), Some(-78.0), Some(300.0)]);
        assert_eq!(fix.lat_deg, Some(43.0));
        assert_eq!(fix.alt_m, Some(300.0));
        assert_eq!(fix.vel_ned, None);
        assert_eq!(fix.h_acc_m, None);
        assert_eq!(fix.fix_type, None);
        assert!(fix.has_fix() && fix.altitude_valid());
        assert!(is_rocket_gps_type("GPS_DATA") && is_rocket_gps_type("GPS_NAV"));
        assert!(!is_rocket_gps_type("SIM_GPS_DATA"));
    }

    #[test]
    fn nav_values_round_trip_and_unknown_markers() {
        let values = nav_values(
            43.0,
            -78.0,
            300.0,
            Some([1.0, 2.0, -3.0]),
            Some(2.5),
            None,
            Some(0.3),
            3,
            12,
        );
        assert_eq!(values.len(), GPS_NAV_LEN);
        let fix = GpsFix::from_f32(&values);
        assert_eq!(fix.vel_ned, Some([1.0, 2.0, -3.0]));
        assert_eq!(fix.h_acc_m, Some(2.5));
        assert_eq!(fix.v_acc_m, None);
        assert_eq!(fix.fix_type, Some(3));
        assert_eq!(fix.num_sv, Some(12));

        // Velocities not provided -> s_acc = -1.
        let fc = GpsFix::from_f32(&nav_values(43.0, -78.0, 10.0, None, None, None, None, 3, 9));
        assert_eq!(fc.vel_ned, None);
        assert_eq!(fc.s_acc_m_s, None);

        let no_fix = GpsFix::from_f32(&nav_values(0.0, 0.0, 0.0, None, None, None, None, 0, 0));
        assert!(!no_fix.has_fix());
        let two_d = GpsFix::from_f32(&nav_values(1.0, 1.0, 0.0, None, None, None, None, 2, 5));
        assert!(two_d.has_fix() && !two_d.altitude_valid());
    }
}
