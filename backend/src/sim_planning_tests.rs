use super::*;
use crate::contract_fixtures::{call, station};
use crate::sim_progress as live;

fn app(state: &Arc<AppState>) -> Router {
    routes().with_state(state.clone())
}

fn operational_now(state: &AppState) -> (f32, f32) {
    let cfg = state.fill_targets.lock().unwrap().clone();
    (cfg.nitrous.target_mass_kg, cfg.nitrous.target_pressure_psi)
}

#[tokio::test]
async fn planning_targets_are_kept_apart_from_the_operational_fill_targets() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let app = app(&state);
    let before = operational_now(&state);
    let (status, doc) = call(app.clone(), "GET", TARGETS_PATH, Some("viewer"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(doc["planning"].is_null(), "none set yet");
    assert_eq!(
        doc["operational"]["fill_mass_kg"],
        json!(f64::from(before.0))
    );

    // A viewer cannot set them; an operator can.
    let body = json!({"fill_mass_kg": 7.4, "pressure_psi": 640.0, "source": "flight_setup"});
    let (status, _) = call(
        app.clone(),
        "PUT",
        TARGETS_PATH,
        Some("viewer"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let revision = live::snapshot().revisions.targets;
    let (status, doc) = call(
        app.clone(),
        "PUT",
        TARGETS_PATH,
        Some("operator"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["planning"]["fill_mass_kg"], json!(7.4));
    assert_eq!(doc["planning"]["pressure_psi"], json!(640.0));
    assert_eq!(doc["planning"]["source"], "flight_setup");
    assert_eq!(doc["planning"]["by"], "operator");
    assert!(
        live::snapshot().revisions.targets > revision,
        "pushed as changed"
    );
    assert_eq!(planning_targets(&state).unwrap().fill_mass_kg, 7.4);

    // The operational targets (fill and launch checks) did not move.
    assert_eq!(operational_now(&state), before);

    // Out of range is refused and changes nothing.
    let (status, _) = call(
        app.clone(),
        "PUT",
        TARGETS_PATH,
        Some("operator"),
        Some(json!({"fill_mass_kg": 80.0, "pressure_psi": 640.0})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(planning_targets(&state).unwrap().fill_mass_kg, 7.4);

    // Cleared: none again, the operational ones still as before.
    let (status, doc) = call(app.clone(), "DELETE", TARGETS_PATH, Some("operator"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(doc["planning"].is_null());
    assert_eq!(operational_now(&state), before);
}

#[tokio::test]
async fn a_flight_setup_reports_progress_and_changes_no_station_setting() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let app = app(&state);
    let before = operational_now(&state);
    let (status, _) = call(
        app.clone(),
        "POST",
        FLIGHT_SETUP_PATH,
        Some("viewer"),
        Some(json!({"target_apogee_m": 3000.0})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        app.clone(),
        "POST",
        FLIGHT_SETUP_PATH,
        Some("operator"),
        Some(json!({"target_apogee_m": 5.0})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, reply) = call(
        app.clone(),
        "POST",
        FLIGHT_SETUP_PATH,
        Some("operator"),
        Some(json!({"target_apogee_m": 3000.0})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let task = reply["task"].as_str().unwrap().to_owned();
    // Wait for it to end. Its row as it ended is read by id: other tests end
    // tasks at the same time, and the registry keeps only the newest few.
    let mut ended = None;
    for _ in 0..1200 {
        ended = live::ended_row(&task);
        if ended.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let ended = ended.expect("the Flight setup ended");
    assert_eq!(ended.source, live::Source::Planner);
    assert_eq!(ended.kind, "flight_setup");
    let (_, doc) = call(app.clone(), "GET", FLIGHT_SETUP_PATH, Some("viewer"), None).await;
    match ended.state {
        live::TaskState::Finished => {
            assert_eq!(doc["result"]["solution"]["target_apogee_m"], json!(3000.0));
            assert!(doc["result"]["solution"]["fill_mass_kg"].as_f64().unwrap() > 0.0);
        }
        // The test station may lack the planner's inputs: the reason is stated.
        live::TaskState::Failed => assert!(ended.error.as_deref().is_some_and(|e| !e.is_empty())),
        other => panic!("unexpected end {other:?}"),
    }
    assert_eq!(doc["running"], false);
    // Neither the operational targets nor the planning targets were set by it.
    assert_eq!(operational_now(&state), before);
    assert!(
        planning_targets(&state).is_none(),
        "only Use as targets sets them"
    );
}
