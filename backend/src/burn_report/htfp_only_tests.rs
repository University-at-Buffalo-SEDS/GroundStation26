//! A hybrid test fire with the DAQ absent and no flight computer: the burn
//! report from the HTFP alone (its live stream, its SD launch file, or both),
//! with and without a calibrated 50 kg cell. The capture holds no DAQ
//! telemetry at all; the Valve Board's valve state and tank PT are there.
use super::merge::{Channel, Source};
use super::tests::{Stand, T0, burn, manifest, temp_root};
use super::*;

/// The documented example files (docs/integration/examples/).
const EXAMPLE_TANK: &str = include_str!("../../../docs/integration/examples/HTFP_LAUNCH_0001.CSV");
const EXAMPLE_CHAMBER: &str =
    include_str!("../../../docs/integration/examples/chamber/HTFP_LAUNCH_0001.CSV");

const STAND: Stand = Stand {
    hanging_kg: 40.0,
    prop_kg: 6.0,
    tare: -34.0,
    gap_s: 0.03,
    hz: 200.0,
};
const THRUST_N: f64 = 2200.0;

fn profile(t: f64) -> f64 {
    if (0.1..5.0).contains(&t) {
        THRUST_N
    } else {
        0.0
    }
}

/// The truth: 2200 N for 4.9 s.
fn truth() -> f64 {
    THRUST_N * 4.9
}

/// (t s, kg1000, kg50 or None, chamber psig) at 200 Hz from T0 - 5 s to
/// T0 + 20 s. With a KG50 the rocket hangs from it (the stand of the DAQ
/// tests); without one it stands on the tared KG1000, which reads the thrust.
fn htfp_samples(kg50: bool) -> Vec<(f64, f64, Option<f64>, f64)> {
    let chamber = |t: f64| if (0.1..5.0).contains(&t) { 350.0 } else { 2.0 };
    if kg50 {
        let (k1k, k50, _) = burn(&STAND, profile);
        k1k.iter()
            .zip(&k50)
            .map(|((t, f), (_, r))| (*t, *f, Some(*r), chamber(*t)))
            .collect()
    } else {
        (-1000..=4000)
            .map(|i| {
                let t = i as f64 / 200.0;
                (t, profile(t) / thrust::G, None, chamber(t))
            })
            .collect()
    }
}

fn ms(t: f64) -> i64 {
    T0 + (t * 1000.0).round() as i64
}

/// A launch capture with no DAQ telemetry: the Valve Board's main valve
/// opening at T0 (when `valve`) and a draining tank PT, and, with
/// `live: Some((kg50, scale))`, the HTFP's live stream (`HTFP_LIVE`, chamber
/// role) with its KG1000 times `scale` (to tell it from the SD file). Also the TEMPORARY fed rows
/// (`htfp_chamber_feed`): the HTFP chamber PT in the DAQ chamber channel,
/// here at an impossible 999 psig, which the report must never read.
async fn htfp_capture(
    root: &Path,
    name: &str,
    live: Option<(bool, f64)>,
    valve: bool,
) -> (PathBuf, Manifest) {
    let folder = crate::recording_store::events_dir(root)
        .join("launch")
        .join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let (db, _) = crate::telemetry_db::open_telemetry_db(&folder.join(CAPTURE_FILE))
        .await
        .unwrap();
    let mut rows: Vec<(i64, &str, &str, String, &str)> = Vec::new();
    if valve {
        rows.push((
            T0,
            "VALVE_STATE",
            "VB",
            "[1.0,0.0,0.0,1.0,0.0,0.0,0.0,null]".into(),
            "[]",
        ));
    }
    for i in -200..800 {
        let t = i as f64 * 0.025;
        rows.push((
            ms(t),
            "PRESSURE_TRANSDUCER_CALIBRATED",
            "VB",
            format!("[{}]", 700.0 - 80.0 * t.clamp(0.0, 5.0)),
            "[]",
        ));
        rows.push((
            ms(t),
            crate::htfp_chamber_feed::DATA_TYPE,
            crate::htfp_chamber_feed::SENDER,
            "[999.0]".into(),
            crate::htfp_chamber_feed::PAYLOAD,
        ));
    }
    if let Some((kg50, scale)) = live {
        for (t, f, r, pc) in htfp_samples(kg50) {
            let kg50 = r.map_or("null".to_string(), |r| r.to_string());
            rows.push((
                ms(t),
                crate::htfp_live::DATA_TYPE,
                crate::htfp_live::SOURCE,
                format!("[{},{kg50},{},null,{pc}]", f * scale, f * scale),
                "[]",
            ));
        }
    }
    for (t, kind, sender, values, payload) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,?,?,?,?)")
            .bind(t)
            .bind(t)
            .bind(kind)
            .bind(sender)
            .bind(values)
            .bind(payload)
            .execute(&db)
            .await
            .unwrap();
    }
    db.close().await;
    let m = manifest(name, "test_fire", serde_json::json!({}));
    save_manifest(&folder, &m);
    (folder, m)
}

fn save_manifest(folder: &Path, m: &Manifest) {
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(m).unwrap(),
    )
    .unwrap();
}

/// An HTFP launch file made from a documented example: its header lines
/// (format line with `format_extra` keys appended, records, calibration and
/// channel lines; without `kg50_records` the records line loses `kg50_v`)
/// and the stand burn as rows of its sensors, with or without `kg50_v` rows.
fn add_example_file(
    folder: &Path,
    m: &mut Manifest,
    example: &str,
    format_extra: &str,
    kg50_rows: bool,
    kg50_records: bool,
) {
    let (path, csv, rows) =
        write_example_file(folder, example, format_extra, kg50_rows, kg50_records);
    // The station accepts the file as uploaded.
    let format = crate::board_upload::validate_external(&path, "HTFP").unwrap();
    m.board_sd
        .push(crate::recording_store::board_sd::BoardSdEntry {
            board: "HTFP".into(),
            file: "HTFP_LAUNCH_0001.CSV".into(),
            bytes: csv.len() as u64,
            sha256: "h".into(),
            data_from_ms: T0 - 5_000,
            data_to_ms: T0 + 15_000,
            rows,
            matched_by: "utc_window".into(),
            source: "upload".into(),
            lead_up_file: None,
            lead_up_from_ms: None,
            lead_up_rows: 0,
            link: None,
            sd_format: Some(format),
            relay: None,
            igt_dataset: None,
        });
    save_manifest(folder, m);
}

fn write_example_file(
    folder: &Path,
    example: &str,
    format_extra: &str,
    kg50_rows: bool,
    kg50_records: bool,
) -> (PathBuf, String, u64) {
    let pt_sensor = if example.contains("pressure_role=chamber") {
        "chamber_pressure_v"
    } else {
        "tank_pressure_v"
    };
    let mut csv = String::new();
    for line in example
        .lines()
        .take_while(|l| l.starts_with('#') || l.starts_with("timestamp_ms"))
    {
        if line.starts_with("# seds-sd,") {
            csv.push_str(&format!("{line}{format_extra}\n"));
        } else if line.starts_with("# seds-sd-records,") && !kg50_records {
            let kept: Vec<&str> = line
                .split(',')
                .filter(|e| !e.starts_with("kg50_v:"))
                .collect();
            csv.push_str(&format!("{}\n", kept.join(",")));
        } else if line.starts_with("# channel=kg50_v") && !kg50_records {
            continue;
        } else {
            csv.push_str(&format!("{line}\n"));
        }
    }
    let mut seq = 0;
    for (t, f, r, pc) in htfp_samples(kg50_rows).into_iter().filter(|s| s.0 <= 15.0) {
        let at = ms(t);
        let mut row = |sensor: &str, v: f64| {
            csv.push_str(&format!(
                "{at},{at},{sensor},{v},,{},{v},network,,,{at},1000,{seq}\n",
                v / 400.0
            ));
            seq += 1;
        };
        row("kg1000_v", f);
        if let Some(r) = r {
            row("kg50_v", r);
        }
        if pt_sensor == "chamber_pressure_v" {
            row(pt_sensor, pc);
        } else {
            row(pt_sensor, 700.0 - 80.0 * t.clamp(0.0, 5.0));
        }
        row("load_kg", f);
    }
    let dir = folder
        .join(crate::recording_store::board_sd::BOARD_SD_DIR)
        .join("HTFP");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("HTFP_LAUNCH_0001.CSV");
    std::fs::write(&path, &csv).unwrap();
    (path, csv, seq)
}

fn has_flag(report: &BurnReport, code: &str) -> bool {
    report.quality_flags.iter().any(|f| f.code == code)
}

fn flag_message(report: &BurnReport, code: &str) -> String {
    report
        .quality_flags
        .iter()
        .find(|f| f.code == code)
        .map(|f| f.message.clone())
        .unwrap_or_default()
}

fn assert_impulse(report: &BurnReport) {
    assert!(
        (report.total_impulse_ns - truth()).abs() / truth() < 0.05,
        "impulse {} (truth {})",
        report.total_impulse_ns,
        truth()
    );
}

/// The chamber trace is the HTFP's (350 psig), never the fed 999 psig rows.
fn assert_htfp_chamber(report: &BurnReport, label: &str) {
    let source = report.chamber_pressure_source.clone().unwrap();
    assert_eq!(source.source, "htfp", "{}", source.reason);
    assert_eq!(source.daq, crate::chamber_source::Health::Absent);
    let chamber = report.chamber.clone().unwrap();
    assert!(chamber.valid && chamber.peak_psi == 350.0, "{chamber:?}");
    assert!(report.chamber_curve.iter().all(|[_, p]| *p < 999.0));
    assert_eq!(report.trace_sources.chamber, vec![label.to_string()]);
    assert!(has_flag(report, "chamber_pt_htfp"));
}

/// (i) The HTFP live stream alone: a provisional report from the capture's
/// `HTFP_LIVE` rows, and the same from the live cache's rows.
#[tokio::test]
async fn htfp_live_rows_alone_give_a_provisional_report() {
    let root = temp_root("htfp-live-only");
    let (folder, _) =
        htfp_capture(&root, "2027-01-15_12-00-00_launch", Some((true, 1.0)), true).await;
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .expect("a report from the HTFP live stream");
    assert_eq!(report.status, Status::Provisional);
    assert_eq!(report.ignition_source, "main_valve_open");
    assert!(report.coverage.htfp_live && report.coverage.htfp_live_rows > 1000);
    assert!(!report.coverage.htfp_sd && !report.coverage.daq_sd);
    assert_impulse(&report);
    assert!(!report.kg50_absent);
    assert!(
        report
            .fill_at_ignition_kg
            .is_some_and(|f| (f - 6.0).abs() < 0.3)
    );
    assert_eq!(report.trace_sources.kg1000, vec!["htfp_live"]);
    assert_eq!(report.trace_sources.kg50, vec!["htfp_live"]);
    assert_eq!(report.trace_sources.tank, vec!["valve_board_telemetry"]);
    assert_htfp_chamber(&report, "htfp_live");
    assert!(
        flag_message(&report, "telemetry_only").contains("HTFP live stream"),
        "{:?}",
        report.quality_flags
    );

    // The live provisional report reads the same rows from the live cache.
    let mut inputs = Inputs::default();
    inputs.push_gs(T0, "VALVE_STATE", "VB", &[Some(1.0)]);
    for (t, f, r, pc) in htfp_samples(true) {
        inputs.push_gs(
            ms(t),
            crate::htfp_live::DATA_TYPE,
            crate::htfp_live::SOURCE,
            &[Some(f), r, Some(f), None, Some(pc)],
        );
    }
    let meta = meta_for(
        &crate::recording_store::read_manifest(&folder).unwrap(),
        "x",
        0,
    );
    let live = compute(&inputs, meta).unwrap();
    assert_impulse(&live);
    assert_eq!(live.chamber_pressure_source.unwrap().source, "htfp");
    assert_eq!(live.trace_sources.kg1000, vec!["htfp_live"]);
}

/// (ii) The HTFP SD launch file alone (with `kg50_v`): final, from the file,
/// for both documented examples (ox tank and chamber role).
#[tokio::test]
async fn an_htfp_sd_file_alone_gives_a_final_report() {
    for (i, example) in [EXAMPLE_TANK, EXAMPLE_CHAMBER].into_iter().enumerate() {
        let root = temp_root("htfp-sd-only");
        let name = format!("2027-01-15_13-0{i}-00_launch");
        let (folder, mut m) = htfp_capture(&root, &name, None, true).await;
        add_example_file(&folder, &mut m, example, "", true, true);
        let report = recompute_folder_in(&root, &folder, Some(700.0))
            .await
            .unwrap()
            .expect("a report from the HTFP file");
        assert_eq!(report.status, Status::Final);
        assert!(report.coverage.htfp_sd && report.coverage.htfp_rows > 1000);
        assert!(!report.coverage.htfp_live);
        assert_impulse(&report);
        assert!(!report.kg50_absent && report.fill_at_ignition_kg.is_some());
        assert_eq!(report.trace_sources.kg1000, vec!["htfp_sd"]);
        assert_eq!(report.trace_sources.kg50, vec!["htfp_sd"]);
        if example == EXAMPLE_CHAMBER {
            assert_htfp_chamber(&report, "htfp_sd");
        } else {
            // Both tank PTs read the same: the Valve Board's is used.
            assert_eq!(report.trace_sources.tank, vec!["valve_board_telemetry"]);
            assert!(report.chamber.is_none());
            assert!(report.trace_sources.chamber.is_empty());
        }
    }
}

/// (iii) No calibrated KG50: the file says `kg50_absent=1` and has no
/// `kg50_v` rows. The thrust is g·KG1000, nothing is derived from a fill
/// reading. A file that lists `kg50_v` in its records line but has no rows
/// is read the same way, with a note.
#[tokio::test]
async fn an_htfp_file_without_kg50_gives_a_kg1000_only_report() {
    for (i, (extra, records)) in [(",kg50_absent=1", false), ("", true)]
        .into_iter()
        .enumerate()
    {
        let root = temp_root("htfp-no-kg50");
        let name = format!("2027-01-15_14-0{i}-00_launch");
        let (folder, mut m) = htfp_capture(&root, &name, None, true).await;
        add_example_file(&folder, &mut m, EXAMPLE_CHAMBER, extra, false, records);
        assert_eq!(
            m.board_sd[0].sd_format.as_ref().unwrap().kg50_absent,
            !extra.is_empty()
        );
        let report = recompute_folder_in(&root, &folder, Some(700.0))
            .await
            .unwrap()
            .expect("a report from KG1000 alone");
        assert_eq!(report.status, Status::Final);
        assert_eq!(report.ignition_source, "main_valve_open");
        assert!(report.kg50_absent);
        assert_impulse(&report);
        assert_eq!(report.kg50_term_ns, 0.0);
        assert_eq!(report.fill_at_ignition_kg, None);
        assert_eq!(report.fill_after_kg, None);
        assert_eq!(report.propellant_consumed_kg, None);
        assert_eq!(report.isp_s, None);
        assert_eq!(report.oxidizer_kg, None);
        assert_eq!(report.predicted, None);
        assert_eq!(report.environment.fill_kg, None);
        assert!(report.flags.contains(&"kg50_absent".to_string()));
        assert!(!has_flag(&report, "missing_samples"));
        assert!(report.trace_sources.kg50.is_empty());
        assert_eq!(report.trace_sources.kg1000, vec!["htfp_sd"]);
        assert_htfp_chamber(&report, "htfp_sd");
        let why = flag_message(&report, "kg50_absent");
        if extra.is_empty() {
            assert!(why.contains("lists kg50_v"), "{why}");
        } else {
            assert!(why.contains("kg50_absent=1"), "{why}");
        }
    }
}

/// No KG50 and no valve state either: the ignition is the KG1000 rise.
#[tokio::test]
async fn htfp_live_without_kg50_or_valve_finds_the_burn_on_kg1000() {
    let root = temp_root("htfp-live-no-kg50");
    let (folder, _) = htfp_capture(
        &root,
        "2027-01-15_15-00-00_launch",
        Some((false, 1.0)),
        false,
    )
    .await;
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .expect("a report from the live KG1000");
    assert_eq!(report.ignition_source, "load_cell_detected");
    assert!(
        (report.ignition_ms - T0).abs() <= 100,
        "{}",
        report.ignition_ms - T0
    );
    assert!(report.kg50_absent && report.status == Status::Provisional);
    assert_impulse(&report);
    assert!(flag_message(&report, "kg50_absent").contains("live stream"));
    assert_eq!(report.trace_sources.kg1000, vec!["htfp_live"]);
}

/// (iv) The SD file replaces the live stream once merged: the live rows
/// (here a KG1000 reading 10 % high) no longer enter, and the report is final.
#[tokio::test]
async fn the_htfp_sd_file_replaces_the_live_stream() {
    let root = temp_root("htfp-sd-replaces-live");
    let (folder, mut m) =
        htfp_capture(&root, "2027-01-15_16-00-00_launch", Some((true, 1.1)), true).await;
    let live = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.status, Status::Provisional);
    assert!(live.coverage.htfp_live);
    add_example_file(&folder, &mut m, EXAMPLE_CHAMBER, "", true, true);
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .expect("the final report");
    assert_eq!(report.status, Status::Final);
    assert!(report.coverage.htfp_sd);
    assert!(!report.coverage.htfp_live && report.coverage.htfp_live_rows == 0);
    assert_eq!(report.trace_sources.kg1000, vec!["htfp_sd"]);
    assert_eq!(report.trace_sources.kg50, vec!["htfp_sd"]);
    assert_htfp_chamber(&report, "htfp_sd");
    assert_impulse(&report);
    assert!(live.total_impulse_ns > 1.05 * report.total_impulse_ns);
    // The saved report on disk is the final one.
    assert_eq!(read_report(&folder).unwrap().status, Status::Final);
}

/// DAQ data keeps the top priority: DAQ SD over the HTFP's SD over the DAQ's
/// telemetry over the HTFP live stream, per channel, with the HTFP live
/// stream only filling what the others leave uncovered.
#[test]
fn the_live_stream_is_the_lowest_priority_load_cell_source() {
    let mut inputs = Inputs::default();
    for i in 0..100 {
        let t = T0 + i * 10;
        inputs.push_gs(t, "LOADCELL_WEIGHT_KG", "DAQ", &[Some(1.0)]);
        inputs.push_gs(
            t + 1,
            crate::htfp_live::DATA_TYPE,
            crate::htfp_live::SOURCE,
            &[Some(2.0), Some(3.0), Some(2.0), None, Some(4.0)],
        );
    }
    // The live stream alone past the DAQ telemetry's end.
    for i in 100..200 {
        inputs.push_gs(
            T0 + i * 10,
            crate::htfp_live::DATA_TYPE,
            crate::htfp_live::SOURCE,
            &[Some(2.0), None, Some(2.0), None, Some(4.0)],
        );
    }
    assert!(inputs.htfp_live_kg50_missing);
    let mut resolved = inputs.clone();
    resolved.resolve_live();
    let k1k = &resolved.channels[&Channel::Kg1000];
    assert!(
        k1k.iter()
            .all(|s| (s.t_ms < T0 + 1_000) == (s.source == Source::GsTelemetry))
    );
    assert!(k1k.iter().any(|s| s.source == Source::HtfpLive));
    assert_eq!(resolved.htfp_chamber.len(), 200);
    assert!(resolved.htfp_tank_disabled && !resolved.htfp_chamber_disabled);
    // An HTFP SD file merged: the live stream is left out entirely.
    let mut with_sd = inputs.clone();
    with_sd.merge_external(
        vec![(
            Channel::Kg1000,
            merge::Sample {
                t_ms: T0 + 5_000,
                value: 9.0,
                source: Source::HtfpSd,
            },
        )],
        crate::chamber_source::PressureRole::Chamber,
    );
    with_sd.resolve_live();
    assert!(
        with_sd
            .channels
            .values()
            .flatten()
            .chain(&with_sd.htfp_chamber)
            .all(|s| s.source != Source::HtfpLive)
    );
    // The constants match the live ingest's.
    assert_eq!(merge::HTFP_LIVE_TYPE, crate::htfp_live::DATA_TYPE);
    assert_eq!(merge::HTFP_LIVE_SENDER, crate::htfp_live::SOURCE);
}

/// The motor review (Flight review) reads the HTFP live stream too and
/// leaves the fed chamber rows out.
#[test]
fn the_motor_review_reads_the_htfp_and_not_the_fed_chamber_rows() {
    use crate::flight_review::data::{Data, Row};
    let mut data = Data::default();
    data.rows.push(Row {
        t_ms: T0,
        data_type: "VALVE_STATE".into(),
        sender: "VB".into(),
        values: vec![Some(1.0)],
        payload: None,
    });
    for (t, f, r, pc) in htfp_samples(true) {
        data.rows.push(Row {
            t_ms: ms(t),
            data_type: crate::htfp_live::DATA_TYPE.into(),
            sender: crate::htfp_live::SOURCE.into(),
            values: vec![Some(f), r, Some(f), None, Some(pc)],
            payload: None,
        });
        data.rows.push(Row {
            t_ms: ms(t),
            data_type: crate::htfp_chamber_feed::DATA_TYPE.into(),
            sender: crate::htfp_chamber_feed::SENDER.into(),
            values: vec![Some(999.0)],
            payload: Some(crate::htfp_chamber_feed::PAYLOAD.into()),
        });
    }
    let inputs = crate::flight_review::motor::inputs(&data, Vec::new());
    assert!(!inputs.channels.contains_key(&Channel::Chamber));
    assert!(inputs.htfp_chamber.iter().all(|s| s.value < 999.0));
    let report = compute(
        &inputs,
        Meta {
            id: "x".into(),
            capture_id: None,
            capture_label: "fire".into(),
            mode: "test_fire".into(),
            simulated: false,
            created_ms: 0,
            motor_setup: None,
        },
    )
    .unwrap();
    assert_impulse(&report);
    assert_htfp_chamber(&report, "htfp_live");
}

/// The upload refuses `kg50_v` rows in a file that says `kg50_absent=1`.
#[test]
fn kg50_rows_contradict_kg50_absent() {
    let root = temp_root("htfp-kg50-contradiction");
    let (path, _, _) = write_example_file(&root, EXAMPLE_TANK, ",kg50_absent=1", true, true);
    let error = crate::board_upload::validate_external(&path, "HTFP").unwrap_err();
    assert!(error.contains("kg50_absent=1"), "{error}");
}

/// A test fire whose main valve opened with no load-cell data: no report, so
/// the list names the burn with the reason, and the recording's rows stay as
/// they were. Once the cells' data is there (here the HTFP's live rows), the
/// report takes the entry's place.
#[tokio::test]
async fn a_burn_without_a_report_is_named_with_the_reason() {
    let root = temp_root("no-report");
    let name = "2027-01-15_12-30-00_launch";
    let (folder, _) = htfp_capture(&root, name, None, true).await;
    let db_path = folder.join(CAPTURE_FILE);
    let count = async || {
        let (db, _) = crate::telemetry_db::open_telemetry_db(&db_path)
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM telemetry")
            .fetch_one(&db)
            .await
            .unwrap();
        db.close().await;
        n
    };
    let rows = count().await;
    let run = async || {
        recompute_folder_in(&root, &folder, Some(700.0))
            .await
            .unwrap()
    };
    assert!(run().await.is_none());
    let missing = store::list_missing(&root);
    let mine: Vec<_> = missing.iter().filter(|m| m.id.ends_with(name)).collect();
    assert_eq!(mine.len(), 1, "{missing:?}");
    assert_eq!(
        mine[0].text,
        "No burn report: the main valve opened, but there is no usable load-cell data around it. The recording and its raw data are kept."
    );
    assert!(
        mine[0]
            .capture_id
            .as_deref()
            .is_some_and(|id| id.contains(name))
    );
    assert!(list(&root).iter().all(|r| !r.id.ends_with(name)));
    assert_eq!(count().await, rows);

    let (db, _) = crate::telemetry_db::open_telemetry_db(&db_path)
        .await
        .unwrap();
    for (t, f, r, pc) in htfp_samples(true) {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,?,?,?,'[]')")
            .bind(ms(t))
            .bind(ms(t))
            .bind(crate::htfp_live::DATA_TYPE)
            .bind(crate::htfp_live::SOURCE)
            .bind(format!("[{f},{},{f},null,{pc}]", r.unwrap()))
            .execute(&db)
            .await
            .unwrap();
    }
    db.close().await;
    assert_impulse(&run().await.expect("a report"));
    assert!(
        store::list_missing(&root)
            .iter()
            .all(|m| !m.id.ends_with(name))
    );
}

/// A valve that opened without a burn, and a flight, which has no load
/// cells, lack no report; any other failed calculation of a burn does.
#[test]
fn only_a_burn_can_lack_its_report() {
    let missed = |inputs: &Inputs, mode: &str| {
        missing::is_missed(
            &compute(inputs, super::kg1000_range_tests::meta()).unwrap_err(),
            mode,
        )
    };
    let mut inputs = Inputs::default();
    assert!(!missed(&inputs, "test_fire"));
    inputs.valve_open_ms = vec![T0];
    assert!(!missed(&inputs, "normal"));
    assert!(missed(&inputs, "test_fire"));
    assert!(!missing::is_missed(thrust::NO_THRUST, "test_fire"));
    assert!(missing::is_missed(
        "no KG50 samples before ignition",
        "test_fire"
    ));
}
