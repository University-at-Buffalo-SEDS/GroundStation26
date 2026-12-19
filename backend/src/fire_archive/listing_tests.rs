//! Synthetic fires only: the list's filter, order and plain-language text.
use super::tests::{call, http_state};
use super::*;

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "seds-fire-list-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn record(id: &str, impulse: Option<f64>, status: &str) -> FireRecord {
    FireRecord {
        id: id.into(),
        label: "Test fire".into(),
        date: id[..10].into(),
        source: "burn_report".into(),
        fill_kg: Some(2.0),
        impulse_ns: impulse,
        peak_thrust_n: impulse.map(|i| i / 3.0),
        review: Review {
            status: status.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn no_burn_records_are_hidden_and_accepted_fires_come_first() {
    let data = temp("order");
    for r in [
        record("2031-04-01_010101_hitl", Some(3000.0), "accepted"),
        record("2031-04-02_010101_hitl", Some(3000.0), "rejected"),
        record("2031-04-03_010101_hitl", Some(3000.0), "pending"),
        record("2031-04-04_010101_hitl", Some(3000.0), "accepted"),
        // A 0 N·s record the station rejected.
        record("2031-04-05_010101_hitl", Some(0.0), "pending"),
        // A real fire whose thrust was never measured is not "no burn".
        record("2031-03-01_static_fire", None, "rejected"),
    ] {
        save_record(&data, &r, None).unwrap();
    }
    upgrade::run_with(&data, &[], 1).unwrap();
    let ids = |l: Vec<FireRecord>| l.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(
        ids(listing::list(&data, false)),
        [
            "2031-04-04_010101_hitl",
            "2031-04-01_010101_hitl",
            "2031-04-03_010101_hitl",
            "2031-04-02_010101_hitl",
            "2031-03-01_static_fire",
        ]
    );
    let all = listing::list(&data, true);
    let none = all
        .iter()
        .find(|r| r.id == "2031-04-05_010101_hitl")
        .unwrap();
    assert_eq!(none.status_label, "Rejected");
    assert_eq!(
        none.reason,
        "No burn was detected: the total impulse stayed under 100 N·s."
    );
    // Rejected last, newest first: the no-burn record heads that group.
    assert_eq!(
        ids(all),
        [
            "2031-04-04_010101_hitl",
            "2031-04-01_010101_hitl",
            "2031-04-03_010101_hitl",
            "2031-04-05_010101_hitl",
            "2031-04-02_010101_hitl",
            "2031-03-01_static_fire",
        ]
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn reasons_are_plain_sentences_beside_a_short_status_label() {
    let data = temp("reasons");
    ensure_seeded(&data).unwrap();
    upgrade::run(&data, 1).unwrap();
    let seed_1116 = get(&data, "2026-11-16_static_fire").unwrap();
    assert_eq!(seed_1116.status_label, "Rejected");
    assert_eq!(
        seed_1116.reason,
        "Load cells unreliable, so not used by the motor model. The 2026-12-13 test fire replaces it."
    );
    let seed_1031 = get(&data, "2026-10-31_static_fire").unwrap();
    assert_eq!(seed_1031.status_label, "Rejected");
    assert_eq!(
        seed_1031.reason,
        "The large load cell did not take the load, so only a lower bound of the impulse is known."
    );
    // A migration applied by an older station with the old text is served plain.
    let mut stored = read_record(&archive_dir(&data).join("2026-11-16_static_fire")).unwrap();
    stored.review.reason = "Not a valid fire for the motor model (excluded as in FlightForge's fire registry); the 2026-12-13 test fire replaces it.".into();
    stored.review.reviewed_by = Some("someone".into());
    save_record(&data, &stored, None).unwrap();
    let r = get(&data, "2026-11-16_static_fire").unwrap();
    assert!(!r.reason.contains("FlightForge"), "{}", r.reason);
    assert!(r.reason.starts_with("Not a valid fire"));
    // Pending, accepted and an administrator's own words.
    let mut p = record("2031-05-01_010101_hitl", Some(3000.0), "pending");
    save_record(&data, &p, None).unwrap();
    let served = get(&data, &p.id).unwrap();
    assert_eq!(
        (served.status_label.as_str(), served.reason.as_str()),
        ("Pending review", "Waiting for an administrator's review.")
    );
    p.review.status = "accepted".into();
    save_record(&data, &p, None).unwrap();
    assert_eq!(
        get(&data, &p.id).unwrap().reason,
        "Used by the motor model."
    );
    p.review.reason = "valid fire, KG1000 did not read".into();
    save_record(&data, &p, None).unwrap();
    assert_eq!(
        get(&data, &p.id).unwrap().reason,
        "Valid fire, the large load cell did not read."
    );
    for r in load_all(&data) {
        for text in [&r.reason, &r.status_label] {
            assert!(
                !text.contains("KG1000") && !text.contains("FlightForge"),
                "{text}"
            );
            assert!(text.chars().next().unwrap().is_uppercase(), "{text}");
        }
    }
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn the_route_hides_no_burn_records_unless_asked() {
    let state = http_state().await;
    let data = data_dir(&state);
    save_record(
        &data,
        &record("2031-06-01_010101_hitl", Some(3000.0), "pending"),
        None,
    )
    .unwrap();
    save_record(
        &data,
        &record("2031-06-02_010101_hitl", Some(0.0), "rejected"),
        None,
    )
    .unwrap();
    let ids = |v: &serde_json::Value| -> Vec<String> {
        v["fires"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, list) = call(&state, "GET", "/api/fire_archive", Some("viewer-token"), "").await;
    assert_eq!(ids(&list), ["2031-06-01_010101_hitl"]);
    assert_eq!(list["fires"][0]["status_label"], "Pending review");
    assert_eq!(
        list["fires"][0]["reason"],
        "Waiting for an administrator's review."
    );
    let (_, all) = call(
        &state,
        "GET",
        "/api/fire_archive?include_no_burn=1",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(
        ids(&all),
        ["2031-06-01_010101_hitl", "2031-06-02_010101_hitl"]
    );
}

/// msg393: a station listed fires whose recordings were gone, so their
/// download failed. A listed recording must be downloadable: a fire whose
/// recording is gone stays listed with its own curves but names none.
#[tokio::test]
async fn a_fire_whose_recording_is_gone_names_no_recording() {
    let state = http_state().await;
    let data = data_dir(&state);
    let kept = "groundstation_recording_2031-07-01_10-00-00_000.db";
    let gone = "groundstation_recording_2031-07-02_10-00-00_000.db";
    std::fs::write(data.join(kept), b"recording").unwrap();
    for (id, capture) in [
        ("2031-07-01_100000_hitl", Some(kept)),
        ("2031-07-02_100000_hitl", Some(gone)),
        ("2031-07-03_100000_hitl", None),
    ] {
        let mut r = record(id, Some(3000.0), "pending");
        r.capture_id = capture.map(str::to_owned);
        save_record(&data, &r, Some("t_s,thrust_n\n0,0\n1,3000\n2,0\n")).unwrap();
    }
    let (status, list) = call(&state, "GET", "/api/fire_archive", Some("viewer-token"), "").await;
    assert_eq!(status, StatusCode::OK);
    let fire = |id: &str| {
        list["fires"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .cloned()
            .unwrap()
    };
    let with = fire("2031-07-01_100000_hitl");
    assert_eq!(with["capture_id"], kept);
    assert_eq!(with["capture_missing"], false);
    let without = fire("2031-07-02_100000_hitl");
    assert!(without["capture_id"].is_null(), "{without}");
    assert_eq!(without["capture_missing"], true);
    assert_eq!(without["impulse_ns"], 3000.0, "the fire's own figures stay");
    let never = fire("2031-07-03_100000_hitl");
    assert!(never["capture_id"].is_null());
    assert!(never.get("capture_missing").is_none());
    // Every recording the list still names downloads.
    for f in list["fires"].as_array().unwrap() {
        if let Some(c) = f["capture_id"].as_str() {
            let (status, _) = call(
                &state,
                "GET",
                &format!("/api/recordings/{c}/file"),
                Some("viewer-token"),
                "",
            )
            .await;
            assert_ne!(status, StatusCode::NOT_FOUND, "{c}");
        }
    }
    // The fire's own thrust curve still reads.
    let (status, _) = call(
        &state,
        "GET",
        "/api/fire_archive/2031-07-02_100000_hitl/thrust",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!listing::capture_exists(&data, "../etc/passwd"));
}
