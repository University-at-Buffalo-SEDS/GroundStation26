//! Synthetic fires only: which records are fires, review migrations, the
//! review route and the planner's default fire.
use super::tests::{call, http_state};
use super::*;

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "seds-fire-review-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A burn-report record as older stations stored it (generated label, no
/// ignition time), with made-up values.
fn synthetic(id: &str, impulse: f64, simulated: bool, status: &str) -> FireRecord {
    FireRecord {
        id: id.into(),
        label: format!("HITL run {} UTC", &id[..10]),
        date: id[..10].into(),
        source: "burn_report".into(),
        fill_kg: Some(2.0),
        impulse_ns: Some(impulse),
        impulse_sigma_ns: Some(impulse * 0.1),
        peak_thrust_n: Some(impulse / 3.0),
        simulated,
        review: Review {
            status: status.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn hardware_runs_are_test_fires_with_a_network_time_and_no_date_text() {
    let data = temp("kinds");
    save_record(
        &data,
        &synthetic("2031-02-03_040506_hitl", 3000.0, false, "accepted"),
        None,
    )
    .unwrap();
    save_record(
        &data,
        &synthetic("2031-02-04_040506_hitl", 3000.0, true, "accepted"),
        None,
    )
    .unwrap();
    let fires = load_all(&data);
    let real = fires
        .iter()
        .find(|f| f.id == "2031-02-03_040506_hitl")
        .unwrap();
    assert_eq!(real.label, "Test fire");
    assert!(real.in_fit && real.burn_detected && !real.simulated);
    let expected = 1_927_857_906_000; // 2031-02-03 04:05:06 UTC
    assert_eq!(real.ignition_ms, Some(expected));
    let sim = fires
        .iter()
        .find(|f| f.id == "2031-02-04_040506_hitl")
        .unwrap();
    assert_eq!(sim.label, "Simulated burn");
    assert!(!sim.in_fit, "a simulated run never enters the fit");
    for f in &fires {
        assert!(
            !f.label.contains("UTC") && !f.label.contains("HITL"),
            "{}",
            f.label
        );
    }
    let fit = fit_inputs_in(&data);
    assert_eq!(fit.len(), 1);
    assert_eq!(fit[0].fire_ms, Some(expected));
    // An operator's own label is kept.
    let mut own = synthetic("2031-02-05_040506_hitl", 3000.0, false, "pending");
    own.label = "Bench burn A".into();
    save_record(&data, &own, None).unwrap();
    assert_eq!(get(&data, &own.id).unwrap().label, "Bench burn A");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn a_record_without_a_burn_is_rejected_by_the_station_and_cannot_be_accepted() {
    let data = temp("noburn");
    let mut none = synthetic("2031-03-01_010101_hitl", 0.5, false, "pending");
    save_record(&data, &none, None).unwrap();
    upgrade::run_with(&data, &[], 7).unwrap();
    let r = get(&data, &none.id).unwrap();
    assert_eq!(
        (
            r.review.status.as_str(),
            r.review.reason.as_str(),
            r.review.reviewed_by.as_deref()
        ),
        ("rejected", NO_BURN_REASON, Some(STATION_REVIEWER))
    );
    assert!(!r.burn_detected && !r.in_fit);
    let refused = review(
        &data,
        &none.id,
        ReviewBody {
            status: "accepted".into(),
            reason: String::new(),
        },
        "admin",
        8,
    );
    assert_eq!(refused.unwrap_err().0, StatusCode::BAD_REQUEST);
    // A recompute that finds a burn puts the station's rejection back to pending.
    none = read_record(&archive_dir(&data).join(&none.id)).unwrap();
    none.impulse_ns = Some(2500.0);
    none.peak_thrust_n = Some(900.0);
    assert!(auto_review_burn(&mut none, 9));
    assert_eq!(none.review.status, "pending");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn review_migrations_apply_once_by_id_and_never_over_an_administrator() {
    let data = temp("migrate");
    let mut seeded = synthetic("2031-04-01_010101_hitl", 3000.0, false, "accepted");
    seeded.source = "seed".into();
    seeded.review.reviewed_by = Some("seed".into());
    save_record(&data, &seeded, None).unwrap();
    save_record(
        &data,
        &synthetic("2031-04-02_010101_hitl", 3000.0, false, "pending"),
        None,
    )
    .unwrap();
    let mut admin = synthetic("2031-04-03_010101_hitl", 3000.0, false, "pending");
    admin.review.reviewed_by = Some("someone".into());
    save_record(&data, &admin, None).unwrap();
    let m = |id: &str, status: &str| upgrade::Migration {
        id: id.into(),
        status: status.into(),
        reason: format!("migrated {status}"),
    };
    let migrations = [
        m("2031-04-01_010101_hitl", "rejected"),
        m("2031-04-02_010101_hitl", "accepted"),
        m("2031-04-03_010101_hitl", "accepted"),
        m("2031-04-09_010101_hitl", "accepted"),
    ];
    let lines = upgrade::run_with(&data, &migrations, 5).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    let old = get(&data, "2031-04-01_010101_hitl").unwrap();
    assert_eq!(old.review.status, "rejected");
    assert!(old.review.exclude_from_fit && !old.in_fit);
    let new = get(&data, "2031-04-02_010101_hitl").unwrap();
    assert_eq!(
        (
            new.review.status.as_str(),
            new.review.reason.as_str(),
            new.review.reviewed_by.as_deref()
        ),
        (
            "accepted",
            "migrated accepted",
            Some(upgrade::MIGRATION_REVIEWER)
        )
    );
    assert!(new.in_fit);
    assert_eq!(
        get(&data, "2031-04-03_010101_hitl").unwrap().review.status,
        "pending"
    );
    // An administrator's later review stays; the missing record is applied when it appears.
    review(
        &data,
        "2031-04-02_010101_hitl",
        ReviewBody {
            status: "rejected".into(),
            reason: "bad".into(),
        },
        "admin",
        6,
    )
    .unwrap();
    save_record(
        &data,
        &synthetic("2031-04-09_010101_hitl", 3000.0, false, "pending"),
        None,
    )
    .unwrap();
    let lines = upgrade::run_with(&data, &migrations, 7).unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        get(&data, "2031-04-02_010101_hitl").unwrap().review.status,
        "rejected"
    );
    assert_eq!(
        get(&data, "2031-04-09_010101_hitl").unwrap().review.status,
        "accepted"
    );
    assert!(upgrade::run_with(&data, &migrations, 8).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn the_shipped_migrations_parse_and_name_only_ids() {
    let text = include_str!("../../config/fire_archive_seed/review_migrations.json");
    let v: serde_json::Value = serde_json::from_str(text).unwrap();
    for m in v["migrations"].as_array().unwrap() {
        assert!(safe_id(m["id"].as_str().unwrap()));
        assert!(matches!(
            m["status"].as_str(),
            Some("accepted" | "rejected")
        ));
        assert_eq!(
            m.as_object().unwrap().len(),
            3,
            "id, status and reason only: {m}"
        );
    }
}

#[test]
fn the_planner_uses_the_most_recent_valid_fire_by_default() {
    let data = temp("planner");
    let mut older = synthetic("2031-05-01_120000_hitl", 2000.0, false, "accepted");
    older.ignition_ms = Some(1_000);
    let mut newer = synthetic("2031-05-01_090000_hitl", 4000.0, false, "accepted");
    newer.ignition_ms = Some(2_000);
    let rejected = synthetic("2031-05-02_090000_hitl", 4000.0, false, "rejected");
    for r in [&older, &newer, &rejected] {
        save_record(&data, r, None).unwrap();
    }
    let eligible = fit_inputs_in(&data);
    assert_eq!(eligible.len(), 2);
    let (chosen, warnings) = crate::apogee_planner::selected_fires(eligible.clone(), None);
    assert_eq!(chosen.len(), 1);
    assert_eq!(chosen[0].id, newer.id, "newest by ignition time, not by id");
    assert!(warnings.is_empty());
    let both = [older.id.clone(), newer.id.clone(), rejected.id.clone()];
    let (chosen, warnings) = crate::apogee_planner::selected_fires(eligible, Some(&both));
    assert_eq!(chosen.len(), 2);
    assert_eq!(
        warnings.len(),
        1,
        "the rejected fire is left out with a warning"
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn the_review_route_needs_an_administrator_and_is_audited() {
    let state = http_state().await;
    let data = data_dir(&state);
    save_record(
        &data,
        &synthetic("2031-06-01_010101_hitl", 3000.0, false, "pending"),
        None,
    )
    .unwrap();
    let uri = "/api/fire_archive/2031-06-01_010101_hitl/review";
    let body = r#"{"status":"accepted","reason":"valid fire"}"#;
    for token in [None, Some("viewer-token"), Some("op-token")] {
        let (status, _) = call(&state, "POST", uri, token, body).await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "{token:?}: {status}"
        );
    }
    let (status, v) = call(&state, "POST", uri, Some("admin-token"), body).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["review"]["status"], "accepted");
    assert_eq!(v["review"]["reason"], "valid fire");
    assert_eq!(v["review"]["reviewed_by"], "administrator");
    assert!(v["review"]["reviewed_ms"].as_i64().is_some());
    assert_eq!(
        (v["in_fit"].as_bool(), v["burn_detected"].as_bool()),
        (Some(true), Some(true))
    );
    assert!(v["ignition_ms"].as_i64().is_some());
    assert_eq!(v["label"], "Test fire");
    let (status, _) = call(
        &state,
        "POST",
        uri,
        Some("admin-token"),
        r#"{"status":"maybe"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &state,
        "POST",
        "/api/fire_archive/nope/review",
        Some("admin-token"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
