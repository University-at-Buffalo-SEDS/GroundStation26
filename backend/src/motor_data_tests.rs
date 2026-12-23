//! The station without the private motor data files (docs/motor-data.md): the
//! physics motor is unavailable with a reason that names the folder, nothing
//! is predicted in its place, and everything else runs.
use crate::apogee_planner::{self as planner, hybrid};
use crate::station_mode::Mode;
use axum::http::StatusCode;
use serde_json::{Value, json};

/// A folder that does not exist.
pub(crate) const NO_DATA: &str = "/station/data/motor_data";

/// Runs the calling test in its own process without the data files, so that it
/// proves the same on a machine that has them. True in that process.
pub(crate) fn without_data() -> bool {
    if in_own_process(NO_DATA) {
        assert!(hybrid::loaded().is_err(), "{NO_DATA} has no files");
        return true;
    }
    false
}

/// Runs the calling test in its own process with the made-up motor
/// (`hybrid::SYNTHETIC_DATA`), so that it gives the same result on every
/// machine, with or without the private files. True in that process.
pub(crate) fn with_synthetic_data() -> bool {
    in_own_process(hybrid::SYNTHETIC_DATA)
}

/// True in a process whose motor data folder is `dir`; elsewhere runs the
/// calling test in a new process with that folder, checks that it passed, and
/// gives false.
fn in_own_process(dir: &str) -> bool {
    if std::env::var(hybrid::DATA_DIR_ENV).as_deref() == Ok(dir) {
        return true;
    }
    let test = std::thread::current().name().unwrap().to_owned();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--nocapture"])
        .env(hybrid::DATA_DIR_ENV, dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

fn names_the_folder(text: &str) {
    assert!(
        text.contains("Motor model unavailable") && text.contains(NO_DATA),
        "{text}"
    );
}

#[tokio::test]
async fn the_planner_refuses_the_physics_motor_and_plans_on_the_measured_one() {
    if !without_data() {
        return;
    }
    let r = planner::tests::rig(Mode::Normal).await;
    let who = planner::tests::principal(true, true);
    let mut settings = planner::settings_snapshot(&r.state);
    settings.motor_model = "physics".into();
    planner::update_settings(&r.state, &who, settings.clone()).unwrap();
    let targets = r.state.fill_targets.lock().unwrap().clone();
    let (status, why) = planner::compute(&r.state, None).unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT);
    names_the_folder(&why);
    assert_eq!(*r.state.fill_targets.lock().unwrap(), targets);
    // The stages that fly no motor have their inputs.
    assert!(planner::prepare_without_motor(&r.state).is_ok());
    // A flight plan or Simulator run of it is refused alike, and the list says so.
    let models =
        crate::flight_plan::motor_models(&r.state, &crate::motor_provider::builtin::offer(None));
    assert_eq!(models[0]["id"], "physics");
    names_the_folder(models[0]["description"].as_str().unwrap());
    let request = crate::flight_plan::Request {
        fill_kg: Some(8.0),
        motor_model: Some("physics".into()),
        ..Default::default()
    };
    let refused = crate::flight_plan::compute(&r.state, &request, None, 1).unwrap_err();
    names_the_folder(&refused.1);
    // The measured curve still plans.
    settings.motor_model = "scaling".into();
    planner::update_settings(&r.state, &who, settings).unwrap();
    let plan = planner::compute(&r.state, None).unwrap();
    assert_eq!(plan.solution.status, "ok");
    assert!(plan.physics_fit.is_none() && plan.flight_grain.is_none());
}

#[tokio::test]
async fn the_live_predictor_says_why_and_predicts_nothing() {
    if !without_data() {
        return;
    }
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    assert_eq!(planner::settings_snapshot(&state).motor_model, "physics");
    crate::live_prediction::ground_tick(&state);
    let view = crate::live_prediction::view(&state);
    assert!(
        view["targets"].is_null() && view["estimate"].is_null(),
        "{view}"
    );
    let motor = crate::motor_prediction::view(&state);
    assert_eq!(motor["available"], false);
    assert!(motor["prediction"].is_null() && crate::motor_prediction::watch_summary().is_none());
    names_the_folder(motor["reason"].as_str().unwrap());
    // The integrated ground test uses the measured curve and says so.
    let upload = crate::igt::thrust_stream::upload_from_prediction(3, 890.0).unwrap();
    names_the_folder(&upload.source);
}

#[test]
fn burn_reports_and_the_archive_work_without_a_prediction() {
    if !without_data() {
        return;
    }
    assert!(
        crate::burn_report::predict(
            6.0,
            600.0,
            99_000.0,
            crate::motor_provider::Purpose::StaticFire
        )
        .is_err()
    );
    let root = crate::recording_export::tests::TestDirectory::new();
    crate::fire_archive::ensure_seeded(&root.0).unwrap();
    let id = "2026-10-31_static_fire";
    let patch = |grain: Option<&str>| crate::fire_archive::Patch {
        grain: grain.map(Into::into),
        notes: Some("checked".into()),
        ..Default::default()
    };
    let refused = crate::fire_archive::apply_patch(&root.0, id, patch(Some("other")), "op", 1);
    let (status, why) = refused.unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT);
    names_the_folder(&why);
    assert_ne!(
        crate::fire_archive::get(&root.0, id).unwrap().review.notes,
        "checked"
    );
    crate::fire_archive::apply_patch(&root.0, id, patch(None), "op", 1).unwrap();
}

/// With the files installed a plan holds the calibration: an export does not.
#[test]
fn exports_leave_the_calibration_out() {
    let fit = json!({"source": "spec", "values": [1.0, 2.0], "sigma_rel": [0.1, 0.2],
                     "reduced_chi2": 0.9, "fire_ids": ["a"]});
    let mut answer = json!({"last_plan": {"physics_fit": fit, "motor_model": "physics"},
                            "applied": {"plan": {"physics_fit": fit}}, "plans": [{"physics_fit": null}]});
    crate::recording_bundle::strip_motor_calibration(&mut answer);
    for kept in [
        &answer["last_plan"]["physics_fit"],
        &answer["applied"]["plan"]["physics_fit"],
    ] {
        assert_eq!(kept["values"], json!([]));
        assert_eq!(kept["sigma_rel"], json!([]));
        assert_eq!(kept["reduced_chi2"], 0.9);
    }
    assert_eq!(answer["plans"][0]["physics_fit"], Value::Null);
}
