//! Launch weather (docs/launch-weather.md): a viewer's view without a plan,
//! a past launch flown from the archive with a typed wind (the synthetic
//! archive answer already in the cache: no network), a launch too far
//! ahead (standard atmosphere, said so), and the places with a synthetic
//! station position and rocket fix through the real serializer.
use super::*;
use crate::launch_weather::open_meteo::{Endpoint, weather_url};

const ARCHIVE: &str = include_str!("../launch_weather/fixtures/archive-890-m-20260815.json");
/// When the archive answer was fetched (2026-12-01T12:00Z).
const FETCHED_MS: i64 = 1_796_126_400_000;

fn places_example() -> Value {
    use crate::antenna::{AltitudeReference, Fix};
    let now = T0;
    let fix = |lat, lon, alt, age_ms, source: &str| Fix {
        latitude: lat,
        longitude: lon,
        altitude_m: Some(alt),
        altitude_reference: AltitudeReference::MeanSeaLevel,
        accuracy_m: Some(2.5),
        geoid_separation_m: None,
        age_ms,
        stale: false,
        source: source.into(),
        manual: false,
    };
    let pad = crate::antenna::positions::Coordinate {
        latitude: 31.7581,
        longitude: -102.0462,
        altitude_m: Some(890.0),
        accuracy_m: Some(3.0),
        source: Default::default(),
    };
    crate::launch_weather::places_from(
        crate::launch_site::COMPILED_DEFAULT,
        false,
        Some(&pad),
        Some(&fix(31.7549, -102.0418, 887.4, 900, "GroundStation")),
        Some(&fix(31.7583, -102.0459, 891.2, 4_200, "FC")),
        now,
    )
}

pub(super) async fn launch_weather(state: &Arc<AppState>, app: &axum::Router, out: &mut Fixtures) {
    let path = crate::launch_weather::PATH;
    let pin = ["now_ms", "checked_ms", "updated_at_ms", "age_s", "label"];
    let mut empty = get_ok(app, path, Some("viewer")).await;
    empty["places"] = places_example();
    pin_fields(&mut empty, &pin);
    out.add("launch-weather/view-empty", empty);
    out.add("launch-weather/places", places_example());

    // 2026-08-15 10:00 in Texas (CDT): the archive's day, already cached.
    let url = weather_url(
        31.758,
        -102.046,
        890.0,
        "2026-08-15T15:00",
        Endpoint::Archive,
    );
    crate::launch_weather::seed_cache_for_test(state, &url, Endpoint::Archive, ARCHIVE, FETCHED_MS);
    let plan = json!({"expected_revision": 0, "plan": {
        "time": "2026-08-15T10:00:00-05:00", "time_zone": "America/Chicago",
        "site": {"latitude": 31.758, "longitude": -102.046, "altitude_m": 890.0},
        "overrides": {"wind_m_s": 6.5}}});
    let (status, mut archive) = call(app.clone(), "PUT", path, Some("operator"), Some(plan)).await;
    assert_eq!(status, StatusCode::OK, "{archive}");
    assert_eq!(archive["weather"]["status"], "cached", "{archive}");
    archive["places"] = places_example();
    pin_fields(&mut archive, &pin);
    out.add("launch-weather/view-archive-typed", archive);

    // Far ahead (2099): no forecast yet, the standard atmosphere, said so.
    let plan = json!({"expected_revision": 1, "plan": {
        "time": "2099-06-20T09:00:00-05:00", "site": {"saved": "launch_site"}, "overrides": {}}});
    let (status, mut ahead) = call(app.clone(), "PUT", path, Some("operator"), Some(plan)).await;
    assert_eq!(status, StatusCode::OK, "{ahead}");
    assert_eq!(ahead["weather"]["status"], "out_of_range", "{ahead}");
    ahead["places"] = places_example();
    pin_fields(&mut ahead, &pin);
    out.add("launch-weather/view-out-of-range", ahead);
    // Leave the station without a plan for the fixtures after this one.
    let (status, _) = call(
        app.clone(),
        "PUT",
        path,
        Some("operator"),
        Some(json!({"expected_revision": 2, "plan": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
