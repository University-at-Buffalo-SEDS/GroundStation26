use super::open_meteo::*;
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::sync::Arc;
use tower::ServiceExt;

type Dir = crate::recording_export::tests::TestDirectory;

// FlightForge's recorded answers (contract/weather-*.json) and its numbers.
const FF_HOUR: &str = "2026-12-10T07:00";
const FF_FETCHED: &str = "2026-12-10T07:04:00Z";
const FF_LOW: &str = include_str!("fixtures/ff-weather-182-m.json");
const FF_HIGH: &str = include_str!("fixtures/ff-weather-890-m.json");
const FF_LOW_PSIA: f64 = 14.537;
const FF_HIGH_PSIA: f64 = 13.310;
// Synthetic answers in Open-Meteo's shape (890 m, the FC launch site's altitude).
const FORECAST: &str = include_str!("fixtures/forecast-890-m-20270116T15.json");
const ARCHIVE: &str = include_str!("fixtures/archive-890-m-20260815.json");

fn without(body: &str, field: &str) -> String {
    let mut answer: serde_json::Value = serde_json::from_str(body).unwrap();
    answer["hourly"].as_object_mut().unwrap().remove(field);
    answer.to_string()
}

fn psia(body: &str, altitude_m: f64) -> f64 {
    read_weather(body, altitude_m, FF_HOUR, FF_FETCHED)
        .unwrap()
        .conditions
        .pressure_psia
        .unwrap()
        .value
}

#[test]
fn the_pressure_is_the_one_at_the_site_as_in_flightforge() {
    let (low, high) = (psia(FF_LOW, 182.0), psia(FF_HIGH, 890.0));
    assert!((low - FF_LOW_PSIA).abs() < 0.002, "{low}");
    assert!((high - FF_HIGH_PSIA).abs() < 0.002, "{high}");
    // Sea-level pressure alone is converted with the site's air temperature.
    for (body, alt, want) in [(FF_LOW, 182.0, FF_LOW_PSIA), (FF_HIGH, 890.0, FF_HIGH_PSIA)] {
        let got = psia(&without(body, "surface_pressure"), alt);
        assert!((got - want).abs() < 0.002, "{alt} m: {got}");
    }
    // ... and never used without that temperature.
    let body = without(&without(FF_HIGH, "surface_pressure"), "temperature_2m");
    assert!(read_weather(&body, 890.0, FF_HOUR, FF_FETCHED).is_err());
    // An answer for another altitude or hour is refused.
    assert!(read_weather(FF_LOW, 890.0, FF_HOUR, FF_FETCHED).is_err());
    assert!(read_weather(FF_LOW, 182.0, "2026-12-10T08:00", FF_FETCHED).is_err());
    let v = read_weather(FF_LOW, 182.0, FF_HOUR, FF_FETCHED)
        .unwrap()
        .conditions;
    let t = v.temperature_c.unwrap();
    assert_eq!(
        (t.source, t.from.as_deref()),
        (Source::WeatherService, Some(SERVICE))
    );
    assert_eq!(
        (t.time.as_str(), t.fetched.as_deref()),
        ("2026-12-10T07:00:00Z", Some(FF_FETCHED))
    );
}

#[test]
fn standard_atmosphere_matches_flightforge() {
    for (altitude, want) in [(0.0, 14.696), (182.0, 14.382), (890.0, 13.210)] {
        let c = standard(altitude, FF_FETCHED);
        let p = c.pressure_psia.unwrap();
        assert!((p.value - want).abs() < 0.001, "{altitude} m: {}", p.value);
        assert_eq!(p.source, Source::StandardAtmosphere);
        assert!(c.wind_m_s.is_none());
    }
}

#[test]
fn what_was_typed_stays() {
    let mut form = read_weather(FF_LOW, 182.0, FF_HOUR, FF_FETCHED)
        .unwrap()
        .conditions;
    let typed = Value {
        value: 13.25,
        source: Source::Typed,
        from: None,
        time: FF_FETCHED.into(),
        fetched: None,
    };
    form.pressure_psia = Some(typed.clone());
    form.update(
        read_weather(FF_HIGH, 890.0, FF_HOUR, FF_FETCHED)
            .unwrap()
            .conditions,
    );
    assert_eq!(form.pressure_psia, Some(typed));
    form.update(standard(890.0, FF_FETCHED));
    assert_eq!(
        form.temperature_c.unwrap().source,
        Source::StandardAtmosphere
    );
    assert!(
        form.wind_m_s.is_none(),
        "wind of another place must not stay"
    );
}

const DAY: i64 = 86_400_000;

#[test]
fn the_endpoint_follows_flightforges_rule() {
    let now = 1_797_638_400_000; // 2026-12-19T00:00Z
    assert_eq!(endpoint_for(now + 3 * DAY, now), Some(Endpoint::Forecast));
    assert_eq!(endpoint_for(now - 30 * DAY, now), Some(Endpoint::Forecast));
    assert_eq!(endpoint_for(now - 90 * DAY, now), Some(Endpoint::Forecast));
    assert_eq!(endpoint_for(now - 91 * DAY, now), Some(Endpoint::Archive));
    assert_eq!(endpoint_for(now + 16 * DAY, now), Some(Endpoint::Forecast));
    assert_eq!(endpoint_for(now + 17 * DAY, now), None);
}

#[test]
fn requests_hold_only_the_rounded_position_the_altitude_and_the_hour() {
    let f = weather_url(41.123456, -100.765432, 890.0, FF_HOUR, Endpoint::Forecast);
    let a = weather_url(41.123456, -100.765432, 890.0, FF_HOUR, Endpoint::Archive);
    for url in [&f, &a] {
        assert!(
            url.contains("latitude=41.12&longitude=-100.77&elevation=890&"),
            "{url}"
        );
        assert!(url.contains("&wind_speed_unit=ms&timezone=GMT&"), "{url}");
        assert!(url.contains("hourly=temperature_2m,surface_pressure,pressure_msl,wind_speed_10m,wind_direction_10m,"), "{url}");
        assert!(!url.contains("41.1234"), "{url}");
    }
    assert!(
        f.starts_with(FORECAST_URL)
            && f.ends_with("start_hour=2026-12-10T07:00&end_hour=2026-12-10T07:00"),
        "{f}"
    );
    assert!(
        f.contains("geopotential_height_500hPa") && !f.contains("100m"),
        "{f}"
    );
    assert!(
        a.starts_with(ARCHIVE_URL) && a.ends_with("start_date=2026-12-10&end_date=2026-12-10"),
        "{a}"
    );
    assert!(
        a.contains("wind_speed_100m,wind_direction_100m") && !a.contains("hPa"),
        "{a}"
    );
}

#[test]
fn the_forecast_gives_the_profile_aloft_and_the_archive_its_100_m_wind() {
    let f = read_weather(FORECAST, 890.0, "2027-01-16T15:00", FF_FETCHED).unwrap();
    // 1000..925 hPa are below or within 50 m of the ground: skipped.
    let p: Vec<u32> = f
        .wind_profile
        .iter()
        .map(|l| l.pressure_hpa.unwrap() as u32)
        .collect();
    assert_eq!(p, [900, 850, 800, 700, 600, 500]);
    assert!((f.wind_profile[0].height_agl_m - 133.0).abs() < 1e-9);
    assert_eq!(f.wind_profile[0].temperature_c, Some(7.5));
    assert!((f.conditions.pressure_psia.unwrap().value - 912.6 / HPA_PER_PSI).abs() < 1e-9);
    assert_eq!(f.conditions.relative_humidity_pct.unwrap().value, 38.0);
    assert_eq!(f.conditions.wind_gust_m_s.unwrap().value, 8.9);
    let a = read_weather(ARCHIVE, 890.0, "2026-08-15T15:00", FF_FETCHED).unwrap();
    assert_eq!(a.wind_profile.len(), 1);
    assert_eq!(
        (a.wind_profile[0].height_agl_m, a.wind_profile[0].speed_m_s),
        (100.0, 5.78)
    );
    assert_eq!(a.conditions.temperature_c.unwrap().value, 31.7);
}

#[test]
fn plan_times_take_their_offset_and_round_to_the_hour() {
    let ms = parse_time("2027-01-16T09:30:00-06:00").unwrap();
    assert_eq!(nearest_hour(ms).0, "2027-01-16T16:00");
    assert_eq!(
        nearest_hour(parse_time("2027-01-16T09:29:59-06:00").unwrap()).0,
        "2027-01-16T15:00"
    );
    assert!(
        parse_time("2027-01-16 09:30").is_err(),
        "no offset: refused"
    );
    assert_eq!(iso_z(ms), "2027-01-16T15:30:00Z");
}

// ------------------------------------------------------------ the station

async fn station() -> (Dir, Arc<AppState>) {
    let root = Dir::new();
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        json!({"version":1,"anonymous":{"view_data":false},"users":[
            {"username":"sim","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"simulator_settings":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name) in [("sim-token", "sim"), ("viewer-token", "viewer")] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).execute(&state.auth_db).await.unwrap();
    }
    crate::sim_weather::load(&state, root.0.clone());
    (root, state)
}

async fn call(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Json,
) -> (StatusCode, Json) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let app = crate::web::router(state.clone(), String::new());
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Json::Null))
}

async fn provider_on(state: &Arc<AppState>) {
    let (status, v) = call(
        state,
        "GET",
        crate::sim_weather::PATH,
        Some("sim-token"),
        Json::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json!({"expected_revision": v["revision"], "values": {crate::sim_weather::SOURCE_PROVIDER: true}});
    let (status, v) = call(
        state,
        "PUT",
        crate::sim_weather::PATH,
        Some("sim-token"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
}

/// The queries the stand-in received, and how many.
type Seen = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;

/// A stand-in for Open-Meteo: `/forecast` and `/archive` answer the
/// fixtures, moved to the hour or day asked for; `fail` answers 503.
async fn service(fail: bool) -> (String, Seen) {
    use axum::extract::Query;
    use axum::routing::get;
    let seen: Seen = Default::default();
    let (s1, s2) = (seen.clone(), seen.clone());
    let app = axum::Router::new()
        .route(
            "/forecast",
            get(
                move |Query(q): Query<BTreeMap<String, String>>| async move {
                    s1.lock().unwrap().push(("forecast".into(), q.clone()));
                    if fail {
                        return (StatusCode::SERVICE_UNAVAILABLE, String::new());
                    }
                    let mut v: Json = serde_json::from_str(FORECAST).unwrap();
                    v["hourly"]["time"] = json!([q["start_hour"]]);
                    (StatusCode::OK, v.to_string())
                },
            ),
        )
        .route(
            "/archive",
            get(
                move |Query(q): Query<BTreeMap<String, String>>| async move {
                    s2.lock().unwrap().push(("archive".into(), q.clone()));
                    let mut v: Json = serde_json::from_str(ARCHIVE).unwrap();
                    let day = q["start_date"].clone();
                    v["hourly"]["time"] = json!(
                        (0..24)
                            .map(|h| format!("{day}T{h:02}:00"))
                            .collect::<Vec<_>>()
                    );
                    (StatusCode::OK, v.to_string())
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn rfc3339(ms: i64) -> String {
    // UTC−6, as an operator in Texas would type it.
    let t = time::OffsetDateTime::from_unix_timestamp(ms / 1000)
        .unwrap()
        .to_offset(time::UtcOffset::from_hms(-6, 0, 0).unwrap());
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn plan_body(rev: &Json, time_ms: i64, overrides: Json) -> Json {
    json!({"expected_revision": rev, "plan": {"time": rfc3339(time_ms), "time_zone": "America/Chicago",
        "site": {"latitude": 31.758, "longitude": -102.046, "altitude_m": 890.0}, "overrides": overrides}})
}

#[tokio::test]
async fn a_future_launch_takes_the_forecast_once_and_a_past_one_the_archive() {
    let _serial = SERIAL.lock().await;
    let (_root, state) = station().await;
    provider_on(&state).await;
    let (base, seen) = service(false).await;
    *TEST_BASE_URL.lock().unwrap() = Some(base);
    let now = now_ms();

    // Viewers read but cannot set; anonymous cannot read.
    let (status, v) = call(&state, "GET", PATH, Some("viewer-token"), Json::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (v["can_edit"].clone(), v["plan"].clone()),
        (json!(false), Json::Null)
    );
    let (status, _) = call(
        &state,
        "PUT",
        PATH,
        Some("viewer-token"),
        plan_body(&v["revision"], now, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&state, "GET", PATH, None, Json::Null).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{status}"
    );

    // In three days: the forecast endpoint, the hour asked, nothing else sent.
    let launch = now + 3 * DAY;
    let (status, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], launch, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let w = &v["weather"];
    assert_eq!(
        (w["status"].as_str(), w["endpoint"].as_str()),
        (Some("fetched"), Some("forecast")),
        "{w}"
    );
    assert_eq!(w["service"], "Open-Meteo.com");
    assert_eq!(
        w["conditions"]["temperature_c"]["source"],
        "weather_service"
    );
    assert_eq!(w["wind_profile"].as_array().unwrap().len(), 6);
    assert!(
        w["fetched_ms"].as_i64().is_some()
            && w["valid_time"].as_str().unwrap().ends_with(":00:00Z")
    );
    assert!(v["label"].as_str().unwrap().contains("forecast"), "{v}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (which, q) = &seen[0];
        assert_eq!(which, "forecast");
        let keys: Vec<&str> = q.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "elevation",
                "end_hour",
                "hourly",
                "latitude",
                "longitude",
                "start_hour",
                "timezone",
                "wind_speed_unit"
            ]
        );
        assert_eq!(
            (
                q["latitude"].as_str(),
                q["longitude"].as_str(),
                q["elevation"].as_str()
            ),
            ("31.76", "-102.05", "890")
        );
        assert_eq!(q["start_hour"], nearest_hour(launch).0);
    }

    // The same plan again: the cache, no request; a typed wind wins and says so.
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], launch, json!({"wind_m_s": 9.5})),
    )
    .await;
    let w = &v["weather"];
    assert_eq!(w["status"], "cached");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        (
            w["conditions"]["wind_m_s"]["value"].as_f64(),
            w["conditions"]["wind_m_s"]["source"].as_str()
        ),
        (Some(9.5), Some("typed"))
    );
    assert_eq!(
        w["conditions"]["wind_from_deg"]["source"],
        "weather_service"
    );
    let snap = current(&state).unwrap().snapshot();
    assert_eq!((snap.provider.as_str(), snap.wind_mps), ("open_meteo", 9.5));

    // Five months ago: the archive, for the day.
    let past = now - 150 * DAY;
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], past, json!({})),
    )
    .await;
    let w = &v["weather"];
    assert_eq!(
        (w["status"].as_str(), w["endpoint"].as_str()),
        (Some("fetched"), Some("archive")),
        "{w}"
    );
    assert_eq!(w["wind_profile"][0]["height_agl_m"], 100.0);
    assert!(w["wind_profile_note"].as_str().unwrap().contains("100 m"));
    assert!(w["model_run_ms"].is_null());
    let (which, q) = seen.lock().unwrap()[1].clone();
    assert_eq!(which, "archive");
    assert_eq!(q["start_date"], nearest_hour(past).0[..10]);
    // The archive answer is kept for good, also on disk.
    let archived = rt(&state)
        .inner
        .lock()
        .unwrap()
        .cache
        .values()
        .filter(|e| e.endpoint == Endpoint::Archive)
        .count();
    assert_eq!(archived, 1);
    assert!(_root.0.join("launch_weather/cache.json").exists());

    // Out of reach ahead: said so, the standard atmosphere, labelled.
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(
            &v["revision"],
            now + 30 * DAY,
            json!({"temperature_c": 4.0}),
        ),
    )
    .await;
    let w = &v["weather"];
    assert_eq!(w["status"], "out_of_range");
    assert!(w["note"].as_str().unwrap().contains("16 days"));
    assert_eq!(
        w["conditions"]["pressure_psia"]["source"],
        "standard_atmosphere"
    );
    assert_eq!(w["conditions"]["temperature_c"]["source"], "typed");
    assert_eq!(seen.lock().unwrap().len(), 2);
    *TEST_BASE_URL.lock().unwrap() = None;
}

#[tokio::test]
async fn offline_or_refused_it_says_so_and_flies_the_standard_atmosphere() {
    let _serial = SERIAL.lock().await;
    let (_root, state) = station().await;
    let now = now_ms();
    // The provider source is off: nothing is asked.
    let (_, v) = call(&state, "GET", PATH, Some("sim-token"), Json::Null).await;
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], now + DAY, json!({})),
    )
    .await;
    assert_eq!(v["weather"]["status"], "disabled", "{v}");
    assert!(
        v["weather"]["note"]
            .as_str()
            .unwrap()
            .contains("Settings › Ground Station › Weather")
    );
    provider_on(&state).await;
    // No network.
    *TEST_BASE_URL.lock().unwrap() = None;
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], now + DAY, json!({"pressure_psia": 13.2})),
    )
    .await;
    let w = &v["weather"];
    assert_eq!(w["status"], "offline", "{w}");
    assert!(
        w["note"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("standard atmosphere")
    );
    assert_eq!(
        w["conditions"]["temperature_c"]["source"],
        "standard_atmosphere"
    );
    assert_eq!(w["conditions"]["pressure_psia"]["source"], "typed");
    assert!(w["wind_profile"].as_array().unwrap().is_empty());
    assert_eq!(current(&state).unwrap().snapshot().provider, "assumed");
    // The service refusing.
    let (base, _) = service(true).await;
    *TEST_BASE_URL.lock().unwrap() = Some(base);
    let (_, v) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&v["revision"], now + DAY, json!({})),
    )
    .await;
    assert_eq!(v["weather"]["status"], "failed", "{v}");
    // A stale revision is a conflict.
    let (status, _) = call(
        &state,
        "PUT",
        PATH,
        Some("sim-token"),
        plan_body(&json!(0), now, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    *TEST_BASE_URL.lock().unwrap() = None;
}

#[tokio::test]
async fn the_planner_and_the_launch_day_predictions_fly_the_plan() {
    let _serial = SERIAL.lock().await;
    let (_root, state) = station().await;
    crate::apogee_planner::load(&state, _root.0.clone());
    provider_on(&state).await;
    let (base, _) = service(false).await;
    *TEST_BASE_URL.lock().unwrap() = Some(base);
    let launch = now_ms() + 2 * 3_600_000;
    let site = crate::apogee_planner::launch_site(&state);
    let (_, v) = call(&state, "GET", PATH, Some("sim-token"), Json::Null).await;
    let body = json!({"expected_revision": v["revision"], "plan": {"time": rfc3339(launch), "site": {"saved": "launch_site"}}});
    let (status, v) = call(&state, "PUT", PATH, Some("sim-token"), body).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["weather"]["place"]["source"], "launch_site");
    // The planner's inputs (and so the Simulator's runs).
    let prepared = crate::apogee_planner::prepare_without_motor(&state).unwrap();
    let w = &prepared.input.weather;
    assert_eq!(w.provider, "open_meteo");
    assert_eq!(w.valid_time_ms, nearest_hour(launch).1);
    assert_eq!(w.levels.len(), 6);
    // A run that asks for the manual weather itself keeps it.
    let mut settings = crate::apogee_planner::settings_snapshot(&state);
    settings.motor_model = "scaling".into();
    let manual_run = crate::apogee_planner::Overrides {
        settings,
        site: None,
        now_ms: None,
        launch_plan: false,
    };
    let prepared = crate::apogee_planner::prepare_with(&state, Some(&manual_run)).unwrap();
    assert_eq!(prepared.input.weather.provider, "manual");
    // The live predictor's sources on launch day at the launch site.
    let r = crate::sim_weather::resolve(&state, &crate::sim_weather::FlightExtras::default());
    assert!(
        r.detail.surface["surface_wind"]
            .label
            .starts_with("launch weather: Open-Meteo forecast"),
        "{:?}",
        r.detail.surface
    );
    assert!(prediction_snapshot(&state, site).is_some());
    // Another place, or another day: not the live predictor's.
    let far = flight_predictor::weather::Site {
        lat_deg: site.lat_deg + 1.0,
        ..site
    };
    assert!(prediction_snapshot(&state, far).is_none());
    *TEST_BASE_URL.lock().unwrap() = None;
}

#[tokio::test]
async fn a_viewer_reads_the_station_position_and_the_rockets_fix() {
    let (_root, state) = station().await;
    let (status, v) = call(&state, "GET", PLACES_PATH, Some("viewer-token"), Json::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["launch_site"]["label"], "FC launch site");
    assert!(v["launch_site"]["altitude_m"].as_f64().is_some());
    for key in ["pad", "ground_station", "rocket"] {
        assert!(v.get(key).is_some(), "{key}: {v}");
    }
    let (status, _) = call(&state, "GET", PLACES_PATH, None, Json::Null).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{status}"
    );
    // A plan at the rocket without a fix says so plainly.
    if v["rocket"].is_null() {
        let (_, view) = call(&state, "GET", PATH, Some("sim-token"), Json::Null).await;
        let body = json!({"expected_revision": view["revision"], "plan": {"time": rfc3339(now_ms()), "site": {"saved": "rocket"}}});
        let (_, v) = call(&state, "PUT", PATH, Some("sim-token"), body).await;
        assert_eq!(v["weather"]["status"], "failed");
        assert!(
            v["weather"]["note"]
                .as_str()
                .unwrap()
                .contains("no GPS fix"),
            "{v}"
        );
    }
}
