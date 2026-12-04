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

/// HTFP_LIVE display rows, chamber value at index 4 when given.
fn htfp_rows(chamber: Option<f32>) -> Vec<TelemetryRow> {
    (0..5)
        .map(|i| TelemetryRow {
            timestamp_ms: NOW - 100 + i * 20,
            data_type: crate::htfp_live::DATA_TYPE.into(),
            sender_id: crate::htfp_live::SOURCE.into(),
            values: vec![
                Some(1.0),
                Some(2.0),
                Some(3.0),
                None,
                chamber.map(|p| p + i as f32),
            ],
            over_range: 0,
            over_range_low: 0,
        })
        .collect()
}

#[test]
fn the_chamber_role_without_a_daq_feeds_the_daq_chamber_channel() {
    let c = choice(PressureRole::Chamber, false);
    assert_eq!(c.selected.source, rule::HTFP);
    let mut feed = Feed::default();
    let (rows, message) = feed.rows(&c, NOW, &htfp_rows(Some(350.0)));
    assert!(message.unwrap().contains("temporary stand-in"));
    assert_eq!(rows.len(), 5);
    for (i, (row, src)) in rows.iter().zip(htfp_rows(Some(350.0))).enumerate() {
        assert_eq!(
            (row.data_type.as_str(), row.sender_id.as_str()),
            ("COMBUSTION_CHAMBER_PRESSURE", "DAQ")
        );
        // The same psig at the HTFP sample's time.
        assert_eq!(row.timestamp_ms, src.timestamp_ms);
        assert_eq!(row.values, vec![Some(350.0 + i as f32)]);
        assert!(feed.is_injected(row));
    }
    // A DAQ row of its own (another value, or another time) is not fed.
    let mut own = rows[0].clone();
    own.values = vec![Some(12.0)];
    assert!(!feed.is_injected(&own));
    own.values = rows[0].values.clone();
    own.timestamp_ms += 1;
    assert!(!feed.is_injected(&own));
    let mut htfp = rows[0].clone();
    htfp.sender_id = "HTFP".into();
    assert!(!feed.is_injected(&htfp));
    // Steady: no further message.
    assert!(feed.rows(&c, NOW + 100, &htfp_rows(Some(1.0))).1.is_none());
}

#[test]
fn a_healthy_daq_chamber_pt_is_never_fed_over() {
    let c = choice(PressureRole::Chamber, true);
    assert_eq!(c.selected.source, rule::DAQ);
    let mut feed = Feed::default();
    let (rows, message) = feed.rows(&c, NOW, &htfp_rows(Some(350.0)));
    assert!(rows.is_empty() && message.is_none());
}

#[test]
fn the_tank_role_or_off_feeds_nothing() {
    for role in [PressureRole::OxTank, PressureRole::Off] {
        let c = choice(role, false);
        assert_eq!(c.selected.htfp, Health::DisabledAtSource);
        let mut feed = Feed::default();
        let (rows, message) = feed.rows(&c, NOW, &htfp_rows(Some(350.0)));
        assert!(rows.is_empty() && message.is_none(), "{role:?}");
        // Even chamber values in the rows (never sent in these roles).
        assert!(!feed.feeding(&c, NOW));
    }
}

#[test]
fn any_daq_chamber_row_stops_the_feed_so_the_sources_never_mix() {
    let c = choice(PressureRole::Chamber, false);
    let mut feed = Feed::default();
    assert_eq!(feed.rows(&c, NOW, &htfp_rows(Some(350.0))).0.len(), 5);
    // The DAQ publishes a chamber row (even an empty one: PT not installed):
    // nothing is fed for the next second.
    feed.observe_daq_row(NOW + 10);
    let (rows, message) = feed.rows(&c, NOW + 20, &htfp_rows(Some(350.0)));
    assert!(rows.is_empty());
    assert!(message.unwrap().contains("no longer"));
    assert!(
        feed.rows(&c, NOW + 1_010, &htfp_rows(Some(350.0)))
            .0
            .is_empty()
    );
    // Silent again for over 1 s: fed again.
    let (rows, message) = feed.rows(&c, NOW + 1_011, &htfp_rows(Some(350.0)));
    assert_eq!(rows.len(), 5);
    assert!(message.is_some());
    // The DAQ present by the rule (a value in the last second) also stops it.
    let mut present = c.clone();
    present.daq_present = true;
    assert!(!feed.feeding(&present, NOW + 5_000));
    // Bins without a chamber value feed nothing.
    assert!(feed.rows(&c, NOW + 5_000, &htfp_rows(None)).0.is_empty());
}

#[test]
fn fed_rows_are_remembered_for_the_cache_window_only() {
    let c = choice(PressureRole::Chamber, false);
    let mut feed = Feed::default();
    let first = feed.rows(&c, NOW, &htfp_rows(Some(350.0))).0;
    let mut later = htfp_rows(Some(350.0));
    for r in &mut later {
        r.timestamp_ms += REMEMBER_MS + 1_000;
    }
    let second = feed.rows(&c, NOW, &later).0;
    assert!(!feed.is_injected(&first[0]));
    assert!(feed.is_injected(&second[0]));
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
            "burn_report/capture_inputs.rs",
            "post-fire report from the capture database; skips fed rows (sql_not_fed)",
        ),
        (
            "burn_report/merge.rs",
            "the report's channel table, read through burn_report.rs",
        ),
        ("watch.rs", "watch display item"),
        ("raw_stream/serve.rs", "raw stream display labels"),
        ("test_fire_csv.rs", "export"),
        ("flight_review/data.rs", "review plots"),
        ("diagrams.rs", "live diagram display (tests only)"),
        ("recording_export.rs", "export (tests only)"),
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
