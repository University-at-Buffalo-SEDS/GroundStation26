//! New flight options (synthetic values only; FlightForge is never run).
use super::*;
use crate::flightforge_worker::tests::{SERIAL, checked as checked_opts, fake, ff_run};
use crate::flightforge_worker::{connected, coupled, progress_id};
use crate::sim_progress as live;
use std::sync::Arc;

fn craft() -> Craft {
    let mut vehicle = Map::new();
    vehicle.insert("dry_mass_kg".into(), json!(20.0));
    vehicle.insert("diameter_m".into(), json!(0.1));
    vehicle.insert("cd_scale".into(), json!(9.0));
    let mut rail = Map::new();
    rail.insert("length_m".into(), json!(6.0));
    rail.insert("angle_deg".into(), json!(2.0));
    rail.insert("azimuth_deg".into(), json!(10.0));
    Craft { vehicle, rail }
}

#[test]
fn typed_numbers_are_checked_against_their_fields() {
    let mut m = Map::new();
    m.insert("dry_mass_kg".into(), json!(25.0));
    m.insert("cd".into(), Value::Null);
    let ok = checked_numbers(&m, VEHICLE).unwrap();
    assert_eq!(ok.get("dry_mass_kg"), Some(&json!(25.0)));
    assert!(!ok.contains_key("cd"), "a blank stays FlightForge's own");
    m.insert("drogue_descent_m_s".into(), json!(500.0));
    let e = checked_numbers(&m, VEHICLE).unwrap_err();
    assert!(e.contains("Under drogue") && e.contains("100"), "{e}");
    let mut odd = Map::new();
    odd.insert("throat_mm".into(), json!(30.0));
    assert!(checked_numbers(&odd, VEHICLE).is_err());
}

#[test]
fn a_typed_wind_drops_the_profile_and_wins() {
    let profile = vec![json!({"altitude_agl_m": 100.0, "speed_m_s": 7.0, "from_deg": 270.0})];
    let mut typed = Map::new();
    typed.insert("temperature_c".into(), json!(15.0));
    let (c, p, notes) = with_typed(None, profile.clone(), &typed, 0);
    assert_eq!(p.len(), 1, "a typed temperature keeps the profile");
    assert!(notes.is_empty());
    assert_eq!(c.unwrap().temperature_c.unwrap().source, Source::Typed);
    typed.insert("wind_m_s".into(), json!(3.0));
    let (c, p, notes) = with_typed(None, profile, &typed, 0);
    assert!(p.is_empty());
    assert_eq!(notes.len(), 1);
    assert_eq!(c.unwrap().wind_m_s.unwrap().value, 3.0);
}

#[test]
fn the_landing_and_ground_track_come_from_the_pad() {
    let flight = json!({"pad": {"lat": 40.0, "lon": -100.0, "altitude_m": 300.0},
        "landing": {"predicted": {"east_m": 300.0, "north_m": -400.0, "up_m": 0.0}},
        "track": {"time_s": [0.0, 1.0, 2.0], "east_m": [0.0, 100.0, 300.0], "north_m": [0.0, -100.0, -400.0]}});
    let l = landing_of(&flight);
    assert_eq!(l["distance_m"], json!(500.0));
    let b = l["bearing_deg"].as_f64().unwrap();
    assert!((b - 143.1).abs() < 0.3, "{b}");
    let t = ground_track(&flight, 300);
    assert_eq!(t.len(), 3);
    assert_eq!(t[0], [40.0, -100.0]);
    assert!(landing_of(&json!({})).is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_options_are_checked_and_each_off_choice_says_why() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    let req = |f: &dyn Fn(&mut Request)| {
        let mut r = Request {
            run_id: "sim-2".into(),
            weather: Some("standard".into()),
            ..Default::default()
        };
        f(&mut r);
        r
    };
    let off = || Err::<(), String>("not offered".into());
    // Thrust from defaults to the package when it can burn in flight; the planner's drag scale is clamped.
    let c = check(&state, &req(&|_| {}), Ok(()), craft(), off(), off(), 0).unwrap();
    assert!(c.coupled);
    assert_eq!(c.vehicle["cd_scale"], json!(5.0));
    assert!(c.conditions.is_none(), "standard air sends no weather");
    let c = check(
        &state,
        &req(&|r| r.thrust_from = Some("saved_run".into())),
        Ok(()),
        craft(),
        off(),
        off(),
        0,
    )
    .unwrap();
    assert!(!c.coupled);
    let e = check(
        &state,
        &req(&|r| r.thrust_from = Some("motor_package".into())),
        off(),
        craft(),
        off(),
        off(),
        0,
    )
    .unwrap_err();
    assert_eq!(e, "not offered");
    // A target needs targets, and nitrogen or both need target_vary.
    let target = |r: &mut Request| {
        r.goal = Some("target".into());
        r.target_apogee_m = Some(3000.0);
    };
    assert!(check(&state, &req(&target), Ok(()), craft(), off(), off(), 0).is_err());
    let c = check(&state, &req(&target), Ok(()), craft(), Ok(()), off(), 0).unwrap();
    assert!(matches!(c.goal, Goal::Target { ref vary, .. } if vary == "fill"));
    let both = |r: &mut Request| {
        target(r);
        r.solve_for = Some("both".into());
    };
    assert!(check(&state, &req(&both), Ok(()), craft(), Ok(()), off(), 0).is_err());
    // No refined values kept, no launch weather plan: refused with the way to fix it.
    let e = check(
        &state,
        &req(&|r| r.refined_vehicle = Some("refined".into())),
        Ok(()),
        craft(),
        off(),
        off(),
        0,
    )
    .unwrap_err();
    assert!(e.contains("Refine page"), "{e}");
    let e = check(
        &state,
        &req(&|r| r.weather = Some("launch_weather".into())),
        Ok(()),
        craft(),
        off(),
        off(),
        0,
    )
    .unwrap_err();
    assert!(e.contains("Launch weather"), "{e}");
    // The station's weather now: the pad and the surface, labelled by source.
    let c = check(
        &state,
        &req(&|r| r.weather = Some("station".into())),
        Ok(()),
        craft(),
        off(),
        off(),
        0,
    )
    .unwrap();
    let cond = c.conditions.unwrap();
    assert_eq!(cond["place"]["source"], "launch_site");
    assert_eq!(cond["wind_m_s"]["source"], "station");
    assert!(cond.get("relative_humidity_pct").is_none());
    // The form names every option, with the reason for each one that is off.
    let doc = describe(
        &state,
        Offer {
            run: ff_run(),
            can_couple: Ok(()),
            targets: off(),
            vary_more: off(),
        },
        0,
    );
    assert_eq!(doc["goal"]["choices"][1]["available"], false);
    assert_eq!(doc["goal"]["choices"][1]["reason"], "not offered");
    assert_eq!(doc["vehicle"]["refined"]["choices"][1]["available"], false);
    assert_eq!(doc["launch"]["weather"]["choices"][0]["available"], false);
    assert_eq!(
        doc["vehicle"]["fields"].as_array().unwrap().len(),
        VEHICLE.len()
    );
}

// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread")]
async fn a_target_solves_through_flightforge_and_keeps_the_landing() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    let (conn, calls) = fake(
        "1.14",
        &["tasks", "flight_simple", "coupled_flight", "targets"],
    );
    let worker = Arc::new(connected(conn).unwrap());
    let dir = coupled::flights_dir(&state);
    let doc = json!({"id": "ffflight-7", "run_id": "sim-2", "run_name": "Run B", "created_ms": 7, "state": "running"});
    coupled::save(&dir, &doc).unwrap();
    live::start(
        &progress_id("ffflight-7"),
        live::Source::Flightforge,
        "coupled_flight",
        "Fly",
        None,
        None,
    );
    let mut opts = checked_opts(true, Some("separated"));
    opts.goal = Goal::Target {
        apogee_m: 3000.0,
        tolerance_m: Some(20.0),
        vary: "fill".into(),
    };
    opts.wind_profile = vec![json!({"altitude_agl_m": 100.0, "speed_m_s": 5.0, "from_deg": 200.0})];
    let st = state.clone();
    tokio::task::spawn_blocking(move || coupled::run_flight(st, worker, doc, ff_run(), opts))
        .await
        .unwrap();
    let saved = coupled::load(&dir, "ffflight-7").unwrap();
    assert_eq!(saved["state"], "finished", "{saved}");
    let r = &saved["result"];
    assert_eq!(r["landing"]["distance_m"], json!(500.0));
    assert_eq!(r["figures"][0]["key"], "apogee");
    assert_eq!(r["notes"][0], "made up note");
    let calls = calls.lock().unwrap().clone();
    let solve = calls
        .iter()
        .find(|c| c["method"] == "targets.solve")
        .unwrap();
    let p = &solve["params"];
    assert_eq!(p["target_apogee_m"], json!(3000.0));
    assert_eq!(p["tolerance_m"], json!(20.0));
    assert_eq!(p["vary"], "fill");
    assert!(
        p["inputs"].get("oxidizer_mass_kg").is_none(),
        "the fill is solved for"
    );
    assert_eq!(p["inputs"]["nitrogen_to_psig"], json!(700.0));
    assert_eq!(p["nozzle_flow"], "separated");
    assert_eq!(p["wind_profile"][0]["speed_m_s"], json!(5.0));
    assert!(!calls.iter().any(|c| c["method"] == "flight.submit"));
}
