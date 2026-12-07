//! The simulated rocket's origin follows the station's configured site.

use super::origin::{DEFAULT_ORIGIN, SimOrigin, configured_origin, resolve};
use super::*;
use crate::antenna::positions::Coordinate;
use crate::launch_site::Site;

const SITE: Site = Site {
    lat_deg: 43.0012345,
    lon_deg: -78.7865432,
    alt_msl_m: 182.4,
};

const OTHER_SITE: Site = Site {
    lat_deg: 32.9901234,
    lon_deg: -106.9754321,
    alt_msl_m: 1401.0,
};

fn pad(altitude_m: Option<f64>) -> Coordinate {
    Coordinate {
        latitude: 42.95,
        longitude: -78.70,
        altitude_m,
        accuracy_m: None,
        source: Default::default(),
    }
}

/// The simulated RF fix (lat, lon, alt_msl_m) the model reports now.
fn gps_nav(sim: &mut FlightSimState) -> [f32; 3] {
    crate::telemetry_schema::initialize().unwrap();
    let packet = sim
        .next_sensor_packet(
            SimSensorSpec {
                dtype: crate::telemetry_schema::data_type("GPS_NAV"),
                sender: Board::RFBoard,
            },
            1_000,
        )
        .unwrap()
        .expect("a GPS_NAV fix");
    let values: Vec<f32> = packet
        .payload()
        .chunks(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    [values[0], values[1], values[2]]
}

fn admin() -> crate::auth::AuthPrincipal {
    crate::proximity_lock::test_support::principal(true, "admin")
}

#[test]
fn the_origin_is_the_launch_site_then_the_pad_then_the_default() {
    let from_site = resolve(Some(SITE), Some(&pad(Some(170.0))));
    assert_eq!(
        from_site,
        SimOrigin {
            lat_deg: SITE.lat_deg,
            lon_deg: SITE.lon_deg,
            alt_msl_m: Some(SITE.alt_msl_m),
        },
        "a configured launch site wins over the pad"
    );
    assert_eq!(
        resolve(None, Some(&pad(Some(170.0)))),
        SimOrigin {
            lat_deg: 42.95,
            lon_deg: -78.70,
            alt_msl_m: Some(170.0),
        },
        "no launch site: the saved pad"
    );
    assert_eq!(
        resolve(None, Some(&pad(None))).alt_msl_m,
        None,
        "a pad without a height keeps heights above the pad"
    );
    assert_eq!(resolve(None, None), DEFAULT_ORIGIN, "neither: the default");
    assert_eq!(
        (DEFAULT_ORIGIN.lat_deg, DEFAULT_ORIGIN.lon_deg),
        (31.7619, -106.485)
    );
}

#[test]
fn the_simulated_fix_reports_from_the_origin() {
    let mut sim = FlightSimState::new();
    let [lat, lon, alt] = gps_nav(&mut sim);
    assert!((f64::from(lat) - DEFAULT_ORIGIN.lat_deg).abs() < 1e-4);
    assert!((f64::from(lon) - DEFAULT_ORIGIN.lon_deg).abs() < 1e-4);
    assert_eq!(alt, 0.0, "no configured height: height above the pad");

    sim.move_origin(resolve(Some(SITE), None));
    let [lat, lon, alt] = gps_nav(&mut sim);
    assert!((f64::from(lat) - SITE.lat_deg).abs() < 1e-4);
    assert!((f64::from(lon) - SITE.lon_deg).abs() < 1e-4);
    assert!(
        (f64::from(alt) - SITE.alt_msl_m).abs() < 0.01,
        "GPS_NAV is MSL: on the pad it reads the site's height, got {alt}"
    );

    // Height above the pad (whatever the model holds after its physics
    // step) adds to the site's MSL height.
    sim.launch_time_ms = Some(1);
    sim.altitude_ft = 1_000.0;
    let [_, _, alt] = gps_nav(&mut sim);
    let above_pad_m = f64::from(sim.altitude_ft * 0.3048);
    assert!(above_pad_m > 100.0, "still in the air: {above_pad_m} m");
    assert!((f64::from(alt) - (SITE.alt_msl_m + above_pad_m)).abs() < 0.05);
}

#[test]
fn a_flight_under_way_keeps_its_origin() {
    let mut sim = FlightSimState::new();
    sim.move_origin(resolve(Some(SITE), None));
    sim.launch_time_ms = Some(10);
    sim.move_origin(resolve(Some(OTHER_SITE), None));
    assert_eq!(sim.origin.lat_deg, SITE.lat_deg, "no jump mid-flight");
    sim.launch_time_ms = None;
    sim.launch_sequence_started_ms = Some(10);
    sim.move_origin(resolve(Some(OTHER_SITE), None));
    assert_eq!(sim.origin.lat_deg, SITE.lat_deg, "nor during the countdown");
}

#[tokio::test]
async fn the_configured_launch_site_sets_the_origin_and_a_reset_picks_up_a_change() {
    let state = crate::state::tests::test_app_state().await;
    crate::launch_site::apply(&state, &admin(), Some(SITE)).unwrap();
    assert_eq!(configured_origin(&state), resolve(Some(SITE), None));

    let mut sim = FlightSimState::new();
    sim.move_origin(configured_origin(&state));
    let [lat, _, _] = gps_nav(&mut sim);
    assert!((f64::from(lat) - SITE.lat_deg).abs() < 1e-4);

    // The administrator moves the site; the next run (Reset Sim, then the
    // refresh its caller makes) starts there without a restart.
    crate::launch_site::apply(&state, &admin(), Some(OTHER_SITE)).unwrap();
    sim.launch_time_ms = Some(10);
    sim.reset(20);
    assert_eq!(sim.origin.lat_deg, SITE.lat_deg, "reset alone keeps it");
    sim.move_origin(configured_origin(&state));
    let [lat, lon, alt] = gps_nav(&mut sim);
    assert!((f64::from(lat) - OTHER_SITE.lat_deg).abs() < 1e-4);
    assert!((f64::from(lon) - OTHER_SITE.lon_deg).abs() < 1e-4);
    assert!((f64::from(alt) - OTHER_SITE.alt_msl_m).abs() < 0.01);
}

/// f64 keeps the configured site well below the f32 wire resolution.
#[test]
fn the_origin_keeps_the_configured_precision() {
    let mut sim = FlightSimState::new();
    sim.move_origin(resolve(Some(SITE), None));
    let mut sum = 0.0_f64;
    for _ in 0..400 {
        sum += f64::from(gps_nav(&mut sim)[0]);
    }
    // The receiver wander (±0.25 m, position.rs) and the f32 wire rounding
    // keep the mean within ~5e-6° of the site.
    assert!((sum / 400.0 - SITE.lat_deg).abs() < 5e-6);
}
