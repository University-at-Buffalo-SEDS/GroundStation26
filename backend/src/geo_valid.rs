//! The one rule for whether a latitude/longitude is a real position, used
//! wherever the station takes in or serves one (rocket GPS, the station and
//! RRLS GPS, the saved pad/launch site, peer and watch positions, tracks).
//!
//! A receiver without a fix, an unset field or a zeroed buffer reads exactly
//! (0, 0), so that point is no fix: it is dropped, served absent/null and
//! written as "No fix" (text) or an empty field (exports), never as 0, 0.

/// Within this of zero in both axes counts as the (0, 0) no-fix point
/// (the same tolerance as the app's `DeviceFix::checked`).
const NULL_ISLAND_EPS_DEG: f64 = 0.000_001;

/// The text for a missing or invalid position.
pub const NO_FIX_TEXT: &str = "No fix";

/// Finite, |lat| <= 90, |lon| <= 180 and not (0, 0).
pub fn valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && lat.abs() <= 90.0
        && lon.abs() <= 180.0
        && !(lat.abs() < NULL_ISLAND_EPS_DEG && lon.abs() < NULL_ISLAND_EPS_DEG)
}

/// The position when it is a real one.
pub fn checked_lat_lon(lat: f64, lon: f64) -> Option<(f64, f64)> {
    valid_lat_lon(lat, lon).then_some((lat, lon))
}

/// [`checked_lat_lon`] for an `f32` pair as telemetry carries it (`None` = missing).
pub fn checked_lat_lon_f32(lat: Option<f32>, lon: Option<f32>) -> Option<(f64, f64)> {
    checked_lat_lon(f64::from(lat?), f64::from(lon?))
}

/// "lat, lon" with six decimals, or [`NO_FIX_TEXT`] for a missing or invalid position.
pub fn format_lat_lon(position: Option<(f64, f64)>) -> String {
    match position.and_then(|(lat, lon)| checked_lat_lon(lat, lon)) {
        Some((lat, lon)) => format!("{lat:.6}, {lon:.6}"),
        None => NO_FIX_TEXT.to_string(),
    }
}

/// One coordinate for a CSV/KML export cell: `decimals` places, or an empty
/// field when the position is missing or invalid.
pub fn export_coord(position: Option<(f64, f64)>, decimals: usize) -> (String, String) {
    match position.and_then(|(lat, lon)| checked_lat_lon(lat, lon)) {
        Some((lat, lon)) => (format!("{lat:.decimals$}"), format!("{lon:.decimals$}")),
        None => (String::new(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_zero_non_finite_and_out_of_range_are_no_fix() {
        assert!(valid_lat_lon(42.9999829, -78.7915133));
        assert!(valid_lat_lon(0.0, 0.5), "on the equator is a real place");
        assert!(valid_lat_lon(-0.01, 0.0), "on the meridian is a real place");
        for (lat, lon) in [
            (0.0, 0.0),
            (-0.0, 0.0),
            (0.000_000_5, -0.000_000_5),
            (f64::NAN, -78.0),
            (43.0, f64::INFINITY),
            (f64::NEG_INFINITY, 0.0),
            (90.5, 0.0),
            (0.0, -180.5),
        ] {
            assert!(!valid_lat_lon(lat, lon), "{lat}, {lon}");
            assert_eq!(checked_lat_lon(lat, lon), None);
        }
        assert_eq!(checked_lat_lon_f32(Some(0.0), Some(0.0)), None);
        assert_eq!(checked_lat_lon_f32(None, Some(-78.0)), None);
        assert_eq!(
            checked_lat_lon_f32(Some(43.0), Some(-78.5)),
            Some((43.0, -78.5))
        );
    }

    #[test]
    fn text_says_no_fix_and_exports_leave_the_field_empty() {
        assert_eq!(
            format_lat_lon(Some((42.9999829, -78.7915133))),
            "42.999983, -78.791513"
        );
        for missing in [None, Some((0.0, 0.0)), Some((f64::NAN, 1.0))] {
            assert_eq!(format_lat_lon(missing), "No fix");
            assert_eq!(export_coord(missing, 7), (String::new(), String::new()));
        }
        assert_eq!(
            export_coord(Some((43.0, -78.5)), 2),
            ("43.00".into(), "-78.50".into())
        );
    }
}
