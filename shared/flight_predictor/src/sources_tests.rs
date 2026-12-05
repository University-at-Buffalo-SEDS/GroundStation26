//! Weather source precedence (sources::resolve).
use crate::fusion::PressureAt;
use crate::sources::{
    Enabled, GroundBaro, ManualEntry, ManualSurface, ROCKET_BARO_LABEL, RocketPressure,
    SourceInputs, SurfaceObs, resolve,
};
use crate::weather::{Level, Site, Snapshot};
use crate::winds::{self, WindLayer};

const SITE: Site = Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.0,
};
const NOW: i64 = 10_000_000;

fn forecast(fetched_ms: i64) -> Snapshot {
    let mut s = Snapshot::calm(SITE);
    s.provider = "open_meteo".into();
    s.fetched_ms = fetched_ms;
    s.wind_mps = 4.0;
    s.wind_from_deg = 300.0;
    s.gust_mps = 2.0;
    s.surface_temp_c = 18.0;
    s.surface_pressure_pa = Some(91_000.0);
    s.relative_humidity_pct = Some(40.0);
    s.levels = vec![
        Level {
            h_agl_m: 800.0,
            speed_mps: 8.0,
            from_deg: 290.0,
            temp_c: Some(12.0),
        },
        Level {
            h_agl_m: 2500.0,
            speed_mps: 15.0,
            from_deg: 280.0,
            temp_c: Some(2.0),
        },
    ];
    s
}

fn manual(entered_ms: i64) -> ManualEntry {
    ManualEntry {
        entered_ms,
        entered_by: "operator".into(),
        surface: ManualSurface {
            wind_mps: 7.0,
            wind_from_deg: 200.0,
            gust_mps: 3.0,
            temp_c: 25.0,
            pressure_hpa: Some(905.0),
            relative_humidity_pct: None,
        },
        levels: vec![Level {
            h_agl_m: 1000.0,
            speed_mps: 12.0,
            from_deg: 210.0,
            temp_c: None,
        }],
    }
}

fn inputs() -> SourceInputs {
    SourceInputs {
        site: SITE,
        now_ms: NOW,
        enabled: Enabled {
            system: true,
            weather_provider: true,
            manual: true,
        },
        forecast: Some(forecast(NOW - 600_000)),
        forecast_label: "forecast (Open-Meteo)".into(),
        observation: None,
        observation_label: "observation (Open-Meteo current)".into(),
        manual: None,
        ground_baro: None,
        ground_baro_max_age_s: 120.0,
        rocket_pressure: None,
        flight_winds: Vec::new(),
        system_note: None,
        provider_note: None,
    }
}

#[test]
fn the_newer_of_forecast_and_manual_wins_and_manual_only_when_newer() {
    let mut i = inputs();
    i.manual = Some(manual(NOW - 1_200_000)); // older than the fetch
    let r = resolve(&i);
    assert_eq!(r.snapshot.wind_mps, 4.0);
    assert_eq!(r.detail.surface["surface_wind"].source, winds::FORECAST);
    assert_eq!(r.detail.layers[0].source, winds::FORECAST);
    i.manual = Some(manual(NOW - 60_000)); // newer
    let r = resolve(&i);
    assert_eq!(r.snapshot.wind_mps, 7.0);
    assert_eq!(r.snapshot.surface_temp_c, 25.0);
    assert_eq!(
        r.detail.surface["surface_wind"].label,
        "manual entry by operator"
    );
    assert_eq!(r.detail.surface["surface_wind"].age_s, Some(60.0));
    // The manual entry has no humidity: the forecast still gives it.
    assert_eq!(
        r.detail.surface["relative_humidity_pct"].source,
        winds::FORECAST
    );
    assert_eq!(r.detail.layers.len(), 1);
    assert_eq!(r.detail.layers[0].source, winds::MANUAL);
    let manual_status = r.detail.sources.iter().find(|s| s.id == "manual").unwrap();
    assert!(manual_status.used_for.contains(&"surface_wind".to_string()));
}

#[test]
fn a_newer_observation_sets_the_surface_and_the_forecast_keeps_the_layers() {
    let mut i = inputs();
    i.observation = Some(SurfaceObs {
        fetched_ms: NOW - 30_000,
        valid_ms: NOW - 30_000,
        temp_c: 21.0,
        pressure_pa: Some(91_200.0),
        wind_mps: 5.5,
        wind_from_deg: 310.0,
        gust_mps: 4.0,
        relative_humidity_pct: Some(35.0),
    });
    let r = resolve(&i);
    assert_eq!(r.snapshot.wind_mps, 5.5);
    assert_eq!(
        r.detail.surface["surface_wind"].label,
        "observation (Open-Meteo current)"
    );
    assert_eq!(r.detail.layers.len(), 2);
    assert_eq!(r.detail.layers[0].label, "forecast (Open-Meteo)");
}

#[test]
fn disabled_sources_are_ignored_and_reported_disabled() {
    let mut i = inputs();
    i.enabled.weather_provider = false;
    i.manual = Some(manual(NOW - 9_000_000));
    let r = resolve(&i);
    assert_eq!(
        r.snapshot.wind_mps, 7.0,
        "manual, though older than the fetch"
    );
    let p = r
        .detail
        .sources
        .iter()
        .find(|s| s.id == "weather_provider")
        .unwrap();
    assert!(!p.enabled && p.available && p.used_for.is_empty());
    assert_eq!(p.note.as_deref(), Some("disabled"));
    i.enabled.manual = false;
    let r = resolve(&i);
    assert_eq!(r.snapshot.wind_mps, 0.0);
    assert_eq!(r.snapshot.provider, "assumed");
    let w = &r.detail.surface["surface_wind"];
    assert_eq!(w.source, winds::ASSUMED);
    assert_eq!(w.note.as_deref(), Some("calm (no wind source)"));
    assert_eq!(r.snapshot.surface_pressure_pa, None);
    assert!(
        r.detail.surface["surface_pressure_pa"]
            .note
            .as_deref()
            .unwrap()
            .contains("standard atmosphere")
    );
    assert!(r.detail.layers.is_empty());
    assert!(
        r.detail
            .layers_note
            .as_deref()
            .unwrap()
            .contains("extrapolated")
    );
    // The model's assumption is flown with the manual-entry uncertainty.
    assert_eq!(r.snapshot.sigmas(NOW).0, 3.0);
}

#[test]
fn the_ground_barometer_beats_the_provider_while_fresh() {
    let mut i = inputs();
    i.ground_baro = Some(GroundBaro {
        t_ms: NOW - 5_000,
        pressure_pa: Some(90_500.0),
        temp_c: Some(16.5),
    });
    let r = resolve(&i);
    assert_eq!(r.snapshot.surface_pressure_pa, Some(90_500.0));
    assert_eq!(r.snapshot.surface_temp_c, 16.5);
    assert_eq!(
        r.detail.surface["surface_pressure_pa"].source,
        winds::MEASURED
    );
    assert_eq!(
        r.snapshot.pressure_source.as_deref(),
        Some("fill-system ground barometer")
    );
    // Stale: the forecast again.
    i.ground_baro.as_mut().unwrap().t_ms = NOW - 600_000;
    let r = resolve(&i);
    assert_eq!(r.snapshot.surface_pressure_pa, Some(91_000.0));
    // The system source disabled: ignored even when fresh.
    i.ground_baro.as_mut().unwrap().t_ms = NOW - 1_000;
    i.enabled.system = false;
    let r = resolve(&i);
    assert_eq!(r.snapshot.surface_pressure_pa, Some(91_000.0));
}

#[test]
fn flight_measurements_come_first_and_are_labelled() {
    let mut i = inputs();
    i.ground_baro = Some(GroundBaro {
        t_ms: NOW - 5_000,
        pressure_pa: Some(90_500.0),
        temp_c: None,
    });
    i.rocket_pressure = Some(RocketPressure {
        at: PressureAt {
            t_ms: NOW - 1_000,
            h_agl_m: 1000.0,
            pressure_pa: 80_000.0,
        },
        in_flight: true,
    });
    let (e, n) = crate::flight::wind_vector(9.0, 250.0);
    i.flight_winds = vec![
        WindLayer {
            h_agl_m: 75.0,
            e_mps: e * 0.5,
            n_mps: n * 0.5,
            weight: 5.0,
            samples: 8,
            newest_ms: NOW - 2_000,
        },
        WindLayer {
            h_agl_m: 825.0,
            e_mps: e,
            n_mps: n,
            weight: 6.0,
            samples: 10,
            newest_ms: NOW - 20_000,
        },
    ];
    let r = resolve(&i);
    let p = &r.detail.surface["surface_pressure_pa"];
    assert!(p.label.starts_with(ROCKET_BARO_LABEL), "{p:?}");
    let ps = r.snapshot.surface_pressure_pa.unwrap();
    assert!(ps > 80_000.0 && ps < 95_000.0, "{ps}");
    assert_eq!(
        r.detail.surface["surface_wind"].label,
        winds::FLIGHT_TRACK_LABEL
    );
    assert!((r.snapshot.wind_mps - 4.5).abs() < 0.01);
    let l = r
        .detail
        .layers
        .iter()
        .find(|l| (l.h_agl_m - 825.0).abs() < 1.0)
        .unwrap();
    assert_eq!(l.label, winds::FLIGHT_TRACK_LABEL);
    assert_eq!(l.age_s, Some(20.0));
    assert!((l.speed_mps - 9.0).abs() < 0.01 && (l.from_deg - 250.0).abs() < 0.1);
    // The forecast layer at 800 m gave way to the estimate; 2500 m stays.
    assert!(
        r.detail
            .layers
            .iter()
            .all(|l| (l.h_agl_m - 800.0).abs() > 1.0)
    );
    assert!(r.detail.layers.iter().any(|l| l.source == winds::FORECAST));
    let s = r.detail.sources.iter().find(|s| s.id == "system").unwrap();
    assert!(s.used_for.contains(&"winds_aloft".to_string()));
    assert!(s.used_for.contains(&"surface_pressure_pa".to_string()));
    assert!(r.detail.density_altitude_m.is_some());
}
