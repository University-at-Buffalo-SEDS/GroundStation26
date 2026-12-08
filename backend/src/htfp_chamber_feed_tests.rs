use super::*;
use crate::chamber_source::{Health, PressureRole};
use crate::htfp_live::chamber_source::Selector;

const NOW: i64 = 1_000_000;

/// The live choice for an HTFP in `role` with chamber readings now and,
/// with `daq`, a healthy DAQ chamber PT reading every 20 ms for 2 s.
fn choice(role: PressureRole, daq: bool) -> Choice {
    let mut sel = Selector::default();
    if daq {
        sel.observe_daq_installed(true);
        for t in (NOW - 2_000..=NOW).step_by(20) {
            sel.observe_daq_pressure(t, Some(15.0));
            sel.observe_daq_range_status(t, Some(0.0));
        }
    }
    sel.observe_htfp(role);
    sel.observe_htfp_chamber(NOW, usize::from(role == PressureRole::Chamber) * 50);
    sel.evaluate_with(NOW, None, None).0
}

#[test]
fn the_chamber_role_without_a_daq_stands_in() {
    let c = choice(PressureRole::Chamber, false);
    assert_eq!(c.selected.source, rule::HTFP);
    assert!(Feed::default().feeding(&c, NOW));
    // Nothing is fed live any more.
    let row = TelemetryRow {
        timestamp_ms: NOW,
        data_type: DATA_TYPE.into(),
        sender_id: SENDER.into(),
        values: vec![Some(350.0)],
        over_range: 0,
        over_range_low: 0,
    };
    assert!(!is_injected(&row));
}

#[test]
fn a_healthy_daq_chamber_pt_is_never_stood_in_for() {
    let c = choice(PressureRole::Chamber, true);
    assert_eq!(c.selected.source, rule::DAQ);
    assert!(!Feed::default().feeding(&c, NOW));
}

#[test]
fn the_tank_role_or_off_never_stands_in() {
    for role in [PressureRole::OxTank, PressureRole::Off] {
        let c = choice(role, false);
        assert_eq!(c.selected.htfp, Health::DisabledAtSource);
        assert!(!Feed::default().feeding(&c, NOW), "{role:?}");
    }
}

#[test]
fn any_daq_chamber_row_ends_the_stand_in_for_a_second() {
    let c = choice(PressureRole::Chamber, false);
    let mut feed = Feed::default();
    assert!(feed.feeding(&c, NOW));
    feed.observe_daq_row(NOW + 10);
    assert!(!feed.feeding(&c, NOW + 20));
    assert!(!feed.feeding(&c, NOW + 1_010));
    assert!(feed.feeding(&c, NOW + 1_011));
    let mut present = c.clone();
    present.daq_present = true;
    assert!(!feed.feeding(&present, NOW + 5_000));
}

#[test]
fn htfp_sd_chamber_rows_become_daq_chamber_rows_from_htfp_sd() {
    let row = |ty: &str, sender: &str| SdRow {
        timestamp_ms: 5,
        data_type: ty.into(),
        sender_id: sender.into(),
        values: vec![351.5],
    };
    let rows = vec![
        row(SD_TYPE, SD_SENDER),
        row("HTFP_SD_KG1000_V", SD_SENDER),
        row("COMBUSTION_CHAMBER_PRESSURE", "DAQ_SD"),
    ];
    assert_eq!(
        sd_rows(&rows),
        vec![row("COMBUSTION_CHAMBER_PRESSURE", "HTFP_SD")]
    );
}

async fn memory_db() -> sqlx::SqlitePool {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::telemetry_db::ensure_telemetry_schema(&db)
        .await
        .unwrap();
    db
}

async fn insert(db: &sqlx::SqlitePool, sender: &str, values: &str, payload: &str) {
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(1,1,?,'COMBUSTION_CHAMBER_PRESSURE',?,?)")
        .bind(sender)
        .bind(values)
        .bind(payload)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
async fn recorded_fed_rows_are_told_apart_by_their_payload() {
    let db = memory_db().await;
    insert(&db, "DAQ", "[350.0]", PAYLOAD).await;
    assert!(!replay_has_daq_chamber(&db).await.unwrap(), "fed rows only");
    insert(&db, "DAQ", "[null]", "[]").await;
    assert!(
        !replay_has_daq_chamber(&db).await.unwrap(),
        "an empty DAQ row is no reading"
    );
    let filter = sql_not_fed(&db).await;
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM telemetry WHERE data_type='COMBUSTION_CHAMBER_PRESSURE'{filter}"
    )))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(n, 1, "the burn report reads the DAQ's own rows only");
    insert(&db, "DAQ_SD", "[12.0]", "[]").await;
    assert!(replay_has_daq_chamber(&db).await.unwrap());
}

/// Every reader of the DAQ chamber channel, and why the fed rows are safe
/// there. A new one must be added here, with its reason.
#[test]
fn every_daq_chamber_channel_consumer_is_display_record_or_gated() {
    let allowed: &[(&str, &str)] = &[
        (
            "telemetry_task/derived/packet_values.rs",
            "the producer: the DAQ's own rows from its packets; fed rows never enter the telemetry task",
        ),
        (
            "htfp_live/chamber_source.rs",
            "the chamber source rule's DAQ side (docs only); htfp_live.rs skips fed rows",
        ),
        (
            "htfp_live.rs",
            "the broadcast reader feeding the rule; skips is_injected rows",
        ),
        ("htfp_chamber_feed.rs", "this feed"),
        (
            "daq_pt_sensor.rs",
            "display-only no-sensor status of the DAQ's own packets in the telemetry task (tests name the row); fed rows never enter the telemetry task",
        ),
        (
            "burn_report/capture_inputs.rs",
            "post-fire report from the capture database; skips fed rows (sql_not_fed)",
        ),
        (
            "burn_report/merge.rs",
            "the report's channel table, read through burn_report.rs",
        ),
        ("watch.rs", "watch display item"),
        (
            "motor_prediction.rs",
            "the motor prediction's test-fire overlay (display only): the live chamber series beside the predicted curve",
        ),
        ("raw_stream/serve.rs", "raw stream display labels"),
        ("test_fire_csv.rs", "export"),
        ("flight_review/data.rs", "review plots"),
        ("diagrams.rs", "live diagram display (tests only)"),
        ("recording_export.rs", "export (tests only)"),
        (
            "loadcell.rs",
            "only the name of the station chamber calibration's own derived row (COMBUSTION_CHAMBER_PRESSURE_CALIBRATED, from the DAQ's volts, display and record only)",
        ),
    ];
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![src.clone()];
    let mut found = Vec::new();
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        let rel = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let test_file = rel.ends_with("_tests.rs")
            || rel.ends_with("/tests.rs")
            || rel.contains("/tests/")
            || rel.contains("_tests/");
        if test_file || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        if std::fs::read_to_string(&path)
            .unwrap()
            .contains("COMBUSTION_CHAMBER_PRESSURE")
        {
            found.push(rel);
        }
    }
    for file in &found {
        assert!(
            allowed.iter().any(|(f, _)| f == file),
            "{file} reads COMBUSTION_CHAMBER_PRESSURE: say why the fed HTFP rows are safe there"
        );
    }
    // The only live broadcast readers: the clients' WebSocket, the raw
    // stream and the HTFP ingest's own selector service.
    let mut subscribers = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        let rel = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.contains("test") || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        if std::fs::read_to_string(&path)
            .unwrap()
            .contains("ws_tx.subscribe()")
        {
            subscribers.push(rel);
        }
    }
    subscribers.sort();
    assert_eq!(
        subscribers,
        ["htfp_live.rs", "raw_stream/serve.rs", "web/ws_session.rs"]
    );
}
