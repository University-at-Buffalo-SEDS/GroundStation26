use super::merge::{Channel, Sample, Source};
use super::thrust::{self, Config, G};
use super::*;

const WINDOW: &str = include_str!("fixtures/fire_20261116_window.csv");

fn window_channel(name: &str) -> Vec<(f64, f64)> {
    WINDOW
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
        .filter_map(|l| {
            let mut f = l.split(',');
            let t = f.next()?.parse::<f64>().ok()?;
            (f.next()? == name).then_some(())?;
            Some((t, f.next()?.parse::<f64>().ok()?))
        })
        .collect()
}

#[test]
fn real_fire_matches_the_python_extraction_with_the_kg50_unloading() {
    let k1k = window_channel("kg1000_kg");
    let k50 = window_channel("kg50_kg");
    let t = thrust::extract(&k1k, &k50, &Config::default()).unwrap();
    // tools/flight_profile/extract_thrust.py: 9192.0 N s nominal.
    assert!(
        (t.total_impulse_ns - 9192.0).abs() / 9192.0 < 0.02,
        "{}",
        t.total_impulse_ns
    );
    assert!(
        (t.kg50_pre_kg - 5.65).abs() < 0.05 && (t.kg50_plateau_kg + 38.2).abs() < 0.5,
        "{t:?}"
    );
    assert!((t.kg50_post_kg + 6.56).abs() < 0.1);
    assert!(t.lifted);
    assert!(
        t.kg50_term_ns > 1800.0 && t.kg50_term_ns < 2400.0,
        "KG50 term {}",
        t.kg50_term_ns
    );
    assert!((t.burn_time_s - 5.65).abs() < 0.3, "{}", t.burn_time_s);
    let codes: Vec<&str> = t.flags.iter().map(|f| f.code.as_str()).collect();
    for code in [
        "kg1000_clamp",
        "kg1000_startup_gap",
        "kg50_supply_dip_spikes",
        "drop_back",
    ] {
        assert!(codes.contains(&code), "{code} missing from {codes:?}");
    }
    assert!(
        t.drop_back_s.is_some_and(|d| (5.2..6.0).contains(&d)),
        "{:?}",
        t.drop_back_s
    );
    assert!(
        t.impulse_sigma_ns > 500.0 && t.impulse_sigma_ns < 1500.0,
        "{}",
        t.impulse_sigma_ns
    );
    // The KG1000 alone (the earlier method) undercounts by about 2 kN s.
    let alone = thrust::extract(
        &k1k,
        &k50,
        &Config {
            kg50_scale: 0.0,
            ..Config::default()
        },
    )
    .unwrap();
    assert!(
        (alone.total_impulse_ns - 7106.0).abs() / 7106.0 < 0.03,
        "{}",
        alone.total_impulse_ns
    );
}

/// A stand burn sampled at `hz`: the rocket of `hanging_kg` (with
/// `prop_kg` of it propellant) hangs from KG50, whose tare reads `tare` at
/// zero load; once thrust exceeds the weight it lifts, crosses a `gap_s`
/// gap with neither cell loaded, then presses KG1000 (with a contact spike).
pub(crate) struct Stand {
    pub(crate) hanging_kg: f64,
    pub(crate) prop_kg: f64,
    pub(crate) tare: f64,
    pub(crate) gap_s: f64,
    pub(crate) hz: f64,
}

pub(crate) fn burn(
    stand: &Stand,
    thrust_n: impl Fn(f64) -> f64,
) -> (Vec<(f64, f64)>, Vec<(f64, f64)>, f64) {
    let dt_fine = 0.0005;
    let mut total = 0.0;
    let mut cum = vec![];
    let mut t = 0.0;
    while t < 20.0 {
        total += thrust_n(t) * dt_fine;
        cum.push(total);
        t += dt_fine;
    }
    let burned = |t: f64| {
        let i = ((t / dt_fine) as usize).min(cum.len() - 1);
        if t <= 0.0 {
            0.0
        } else {
            stand.prop_kg * cum[i] / total
        }
    };
    let (mut k50, mut k1k) = (vec![], vec![]);
    let mut lifted_at: Option<f64> = None;
    let mut t = -5.0;
    while t <= 20.0 {
        let m = stand.hanging_kg - burned(t);
        let th = if t > 0.0 { thrust_n(t) } else { 0.0 };
        let net = th / G - m;
        if net > 0.0 && lifted_at.is_none() {
            lifted_at = Some(t);
        }
        if net <= 0.0 {
            lifted_at = None;
        }
        let in_gap = lifted_at.is_some_and(|l| t - l < stand.gap_s);
        let r = if net > 0.0 {
            stand.tare
        } else {
            stand.tare + m - th / G
        };
        let mut f = if net > 0.0 && !in_gap { net } else { 0.0 };
        if lifted_at.is_some_and(|l| (t - l - stand.gap_s).abs() < 0.5 / stand.hz) {
            f += 40.0; // contact spike as the gap closes
        }
        k50.push((t, r));
        k1k.push((t, f));
        t += 1.0 / stand.hz;
    }
    (k1k, k50, total)
}

fn config_for_synthetic() -> Config {
    // A healthy KG1000 reads its baseline from the start: no startup bridge.
    Config {
        post_window: (12.0, 20.0),
        ..Config::default()
    }
}

#[test]
fn synthetic_lifted_burn_recovers_the_known_impulse() {
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -32.0,
        gap_s: 0.04,
        hz: 200.0,
    };
    let profile = |t: f64| {
        if t < 0.1 {
            0.0
        } else if t < 0.3 {
            2500.0 * (t - 0.1) / 0.2
        } else if t < 3.0 {
            2500.0 - 200.0 * (t - 0.3)
        } else if t < 6.0 {
            1960.0 * (1.0 - (t - 3.0) / 3.0)
        } else {
            0.0
        }
    };
    let (k1k, k50, truth) = burn(&stand, profile);
    let t = thrust::extract(&k1k, &k50, &config_for_synthetic()).unwrap();
    assert!(
        (t.total_impulse_ns - truth).abs() / truth < 0.015,
        "{} vs {truth}",
        t.total_impulse_ns
    );
    assert!(t.lifted && t.startup_fill_impulse_ns == 0.0, "{t:?}");
    assert!(
        t.flags.iter().any(|f| f.code == "gap_closing_transient"),
        "{:?}",
        t.flags
    );
    assert!(t.flags.iter().any(|f| f.code == "drop_back"));
    // The KG1000 alone misses the hanging weight and the tail.
    let alone = thrust::extract(
        &k1k,
        &k50,
        &Config {
            kg50_scale: 0.0,
            ..config_for_synthetic()
        },
    )
    .unwrap();
    assert!(alone.total_impulse_ns < 0.8 * truth);
}

#[test]
fn synthetic_burn_below_the_hanging_weight_is_kg50_only() {
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 1.0,
        tare: 0.0,
        gap_s: 0.04,
        hz: 40.0,
    };
    let profile = |t: f64| {
        if (0.2..4.2).contains(&t) {
            350.0 - 50.0 * (t - 0.2)
        } else {
            0.0
        }
    };
    let (k1k, k50, truth) = burn(&stand, profile);
    let t = thrust::extract(&k1k, &k50, &config_for_synthetic()).unwrap();
    assert!(!t.lifted);
    assert!(
        (t.total_impulse_ns - truth).abs() / truth < 0.03,
        "{} vs {truth}",
        t.total_impulse_ns
    );
    assert!(t.flags.iter().any(|f| f.code == "not_lifted"));
}

fn s(t_ms: i64, value: f64, source: Source) -> Sample {
    Sample {
        t_ms,
        value,
        source,
    }
}

#[test]
fn merge_prefers_daq_and_fills_its_holes_from_telemetry() {
    // DAQ at 400 Hz with a hole 1000-1600 ms; GS at 40 Hz, 7 ms offset.
    let daq: Vec<Sample> = (0..800)
        .map(|i| i * 25 / 10)
        .filter(|t| !(1000..1600).contains(t))
        .map(|t| s(t, 1.0, Source::DaqSd))
        .collect();
    let gs: Vec<Sample> = (0..80)
        .map(|i| s(i * 25 + 7, 2.0, Source::GsTelemetry))
        .collect();
    let merged = merge::merge(&daq, &gs);
    assert!(merged.windows(2).all(|w| w[0].t_ms <= w[1].t_ms));
    let gs_used: Vec<i64> = merged
        .iter()
        .filter(|x| x.source == Source::GsTelemetry)
        .map(|x| x.t_ms)
        .collect();
    assert!(!gs_used.is_empty());
    assert!(
        gs_used.iter().all(|t| (1000..1600).contains(t)),
        "{gs_used:?}"
    );
    assert_eq!(
        merged.iter().filter(|x| x.source == Source::DaqSd).count(),
        daq.len()
    );
    // GS samples beyond the end of the DAQ file are kept too.
    let short: Vec<Sample> = daq.iter().copied().filter(|x| x.t_ms < 500).collect();
    let merged = merge::merge(&short, &gs);
    assert!(
        merged
            .iter()
            .any(|x| x.source == Source::GsTelemetry && x.t_ms > 1900)
    );
}

#[test]
fn daq_rows_need_network_time_and_a_known_sensor() {
    let row =
        merge::parse_daq_line("1794877195300,1234,kg50_network,\"-38.2\",,,,network,,,1234,1000,9")
            .unwrap();
    assert_eq!(row.0, Channel::Kg50);
    assert_eq!(
        (row.1.t_ms, row.1.value, row.1.source),
        (1794877195300, -38.2, Source::DaqSd)
    );
    let calibrated =
        merge::parse_daq_line("1794877195300,1234,kg1000_network,,1,2,250.5,network,,,1234,1000,9")
            .unwrap();
    assert_eq!(calibrated.1.value, 250.5);
    assert!(merge::parse_daq_line("1234,1234,kg50_network,1.0,,,,local,,,1234,1000,9").is_none());
    assert!(
        merge::parse_daq_line("1794877195300,1234,vmon_v,1.0,,,,network,,,1234,1000,9").is_none()
    );
}

// ---------------------------------------------------------------- folders

pub(crate) const T0: i64 = 1_800_000_000_000;

pub(crate) fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "seds-burn-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub(crate) fn manifest(folder: &str, mode: &str, details: serde_json::Value) -> Manifest {
    Manifest {
        format: "seds-gs-event-capture".into(),
        version: 1,
        id: crate::recording_store::RecordingId::event_id(EventKind::Launch, folder),
        event_type: EventKind::Launch,
        title: "Launch".into(),
        label: "Launch".into(),
        event_start_ms: T0 - 2_000,
        event_end_ms: T0 + 60_000,
        window_start_ms: T0 - 60_000,
        window_end_ms: T0 + 90_000,
        pre_roll_s: 58,
        post_roll_s: 30,
        station_mode: mode.into(),
        versions: serde_json::json!({}),
        operator: None,
        result: Some("Landed".into()),
        rows: Default::default(),
        data_from_ms: None,
        data_to_ms: None,
        pre_roll_truncated: false,
        source_segments: vec![],
        saved_at_ms: T0 + 90_000,
        details,
        board_sd: vec![],
        provenance: Some("hardware".into()),
        simulated: false,
    }
}

/// A capture folder holding a synthetic stand burn in its telemetry (40 Hz)
/// and, optionally, a DAQ launch file (200 Hz).
pub(crate) async fn capture_folder(root: &Path, name: &str, mode: &str, with_daq: bool) -> PathBuf {
    let folder = crate::recording_store::events_dir(root)
        .join("launch")
        .join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: 40.0,
    };
    let profile = |t: f64| if (0.1..5.0).contains(&t) { 2200.0 } else { 0.0 };
    let (k1k, k50, _) = burn(&stand, profile);
    let (db, _) = crate::telemetry_db::open_telemetry_db(&folder.join(CAPTURE_FILE))
        .await
        .unwrap();
    let insert = |t: f64, kind: &str, sender: &str, value: String| {
        let ms = T0 + (t * 1000.0).round() as i64;
        (ms, kind.to_owned(), sender.to_owned(), value)
    };
    let mut rows = vec![insert(
        0.0,
        "VALVE_STATE",
        "VB",
        "[1.0,0.0,0.0,1.0,0.0,0.0,0.0,null]".into(),
    )];
    // Telemetry drops 2-3 s of the KG1000 (a radio gap the DAQ file fills).
    rows.extend(
        k1k.iter()
            .filter(|(t, _)| !(2.0..3.0).contains(t))
            .map(|(t, v)| insert(*t, "LOADCELL_WEIGHT_KG", "DAQ", format!("[{v}]"))),
    );
    rows.extend(
        k50.iter()
            .map(|(t, v)| insert(*t, "LOADCELL_50_WEIGHT_KG", "DAQ", format!("[{v}]"))),
    );
    rows.extend((-200..800).map(|i| {
        insert(
            i as f64 * 0.025,
            "PRESSURE_TRANSDUCER_CALIBRATED",
            "VB",
            "[400.0]".into(),
        )
    }));
    for (ms, kind, sender, value) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,?,?,?,'[]')")
            .bind(ms + 40)
            .bind(ms)
            .bind(kind)
            .bind(sender)
            .bind(value)
            .execute(&db)
            .await
            .unwrap();
    }
    db.close().await;
    let mut m = manifest(
        name,
        mode,
        serde_json::json!({"trigger_flight_state": 7, "apogee_plan": {"plan": {"weather": {"surface_temp_c": 18.5}}}}),
    );
    if with_daq {
        add_daq_file(&folder, &mut m, &stand, profile);
    }
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    folder
}

fn add_daq_file(folder: &Path, m: &mut Manifest, stand: &Stand, profile: impl Fn(f64) -> f64) {
    let fast = Stand {
        hz: 200.0,
        ..*stand
    };
    let (k1k, k50, _) = burn(&fast, profile);
    let dir = folder
        .join(crate::recording_store::board_sd::BOARD_SD_DIR)
        .join("DAQ");
    std::fs::create_dir_all(&dir).unwrap();
    let mut csv = String::from(
        "timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence\n",
    );
    for (i, ((t, f), (_, r))) in k1k
        .iter()
        .zip(&k50)
        .enumerate()
        .filter(|(_, ((t, _), _))| *t <= 10.0)
    {
        let ms = T0 + (t * 1000.0).round() as i64;
        csv.push_str(&format!(
            "{ms},{i},kg1000_network,\"{f}\",,,,network,,,{i},1000,{}\n",
            2 * i
        ));
        csv.push_str(&format!(
            "{ms},{i},kg50_network,\"{r}\",,,,network,,,{i},1000,{}\n",
            2 * i + 1
        ));
    }
    std::fs::write(dir.join("DAQ_LAUNCH_0001.CSV"), &csv).unwrap();
    m.board_sd
        .push(crate::recording_store::board_sd::BoardSdEntry {
            board: "DAQ".into(),
            file: "DAQ_LAUNCH_0001.CSV".into(),
            bytes: csv.len() as u64,
            sha256: "x".into(),
            data_from_ms: T0 - 5_000,
            data_to_ms: T0 + 10_000,
            rows: 0,
            matched_by: "utc_window".into(),
            source: "network_download".into(),
            lead_up_file: None,
            lead_up_from_ms: None,
            lead_up_rows: 0,
            link: None,
            sd_format: None,
            relay: None,
            igt_dataset: None,
        });
}

#[tokio::test]
async fn provisional_report_becomes_final_when_the_daq_file_arrives() {
    let root = temp_root("flow");
    let folder = capture_folder(&root, "2027-01-15_08-00-00_launch", "test_fire", false).await;
    let provisional = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(provisional.status, Status::Provisional);
    assert!(
        !provisional.simulated && provisional.coverage.gs_telemetry && !provisional.coverage.daq_sd
    );
    assert!(
        provisional
            .quality_flags
            .iter()
            .any(|f| f.code == "telemetry_only")
    );
    assert_eq!(provisional.ignition_source, "main_valve_open");
    let truth = 2200.0 * 4.9;
    assert!(
        (provisional.total_impulse_ns - truth).abs() / truth < 0.05,
        "{}",
        provisional.total_impulse_ns
    );
    assert!(folder.join(REPORT_FILE).exists() && folder.join(CURVE_FILE).exists());
    let id = provisional.archive_id.clone().expect("archived");
    let fire = crate::fire_archive::get(&root, &id).unwrap();
    assert_eq!(fire.review.status, "pending");
    assert_eq!(
        (fire.ambient_c, fire.supercharge_psi),
        (Some(18.5), Some(700.0))
    );
    assert!(!fire.in_fit, "pending fires stay out of the fit");
    // Same data again: no new notification, nothing changes.
    assert!(
        recompute_folder_in(&root, &folder, Some(700.0))
            .await
            .unwrap()
            .is_none()
    );

    // The DAQ file is attached: final, from the merged series.
    let mut m = crate::recording_store::read_manifest(&folder).unwrap();
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: 40.0,
    };
    add_daq_file(&folder, &mut m, &stand, |t: f64| {
        if (0.1..5.0).contains(&t) { 2200.0 } else { 0.0 }
    });
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let final_report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_report.status, Status::Final);
    assert!(final_report.coverage.daq_sd && final_report.coverage.daq_rows > 1000);
    assert!(
        !final_report
            .quality_flags
            .iter()
            .any(|f| f.code == "telemetry_only")
    );
    assert!(
        (final_report.total_impulse_ns - truth).abs() / truth < 0.03,
        "{}",
        final_report.total_impulse_ns
    );
    assert_eq!(
        final_report.archive_id.as_deref(),
        Some(id.as_str()),
        "the same fire record is updated"
    );
    assert_eq!(read_report(&folder).unwrap().status, Status::Final);
    // Listing and lookup by id.
    let listed = list(&root);
    assert!(
        listed
            .iter()
            .any(|r| r.id == final_report.id && r.status == Status::Final)
    );
    assert_eq!(
        find(&root, &final_report.id).unwrap().total_impulse_ns,
        final_report.total_impulse_ns
    );
    assert!(find(&root, "launch.../etc").is_none() && find(&root, "abort.x").is_none());
    let _ = std::fs::remove_dir_all(&root);
}

/// The mode never makes a report simulated: a HITL fire on hardware is a
/// real report and a real fire (the motor fit may use it); only a simulated
/// source (the capture's provenance) is simulated and kept out of the fit.
#[tokio::test]
async fn only_simulated_sources_mark_reports_simulated_in_any_mode() {
    let root = temp_root("modes");
    for (i, (mode, provenance, simulated)) in [
        ("hitl", "hardware", false),
        ("test_fire", "hardware", false),
        ("integrated_ground_test", "hardware", false),
        ("normal", "hardware", false),
        ("hitl", "firmware_sim", true),
        ("hitl", "internal_flight_sim", true),
    ]
    .into_iter()
    .enumerate()
    {
        let folder =
            capture_folder(&root, &format!("2027-01-1{i}_08-00-00_launch"), mode, true).await;
        set_provenance(&folder, Some(provenance));
        let report = recompute_folder_in(&root, &folder, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.simulated, simulated, "{mode} {provenance}");
        assert_eq!(
            report.quality_flags.iter().any(|f| f.code == "simulated"),
            simulated
        );
        assert_eq!(report.mode, mode);
        let fire = crate::fire_archive::get(&root, report.archive_id.as_ref().unwrap()).unwrap();
        assert_eq!(fire.simulated, simulated, "{mode} {provenance}");
        assert_eq!(
            fire.review.exclude_from_fit, simulated,
            "{mode} {provenance}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn set_provenance(folder: &Path, provenance: Option<&str>) {
    let mut m = crate::recording_store::read_manifest(folder).unwrap();
    m.provenance = provenance.map(str::to_owned);
    m.simulated = crate::flight_review::labels::provenance_simulated(provenance);
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
}

/// Reports and fire records saved before HITL stopped counting as
/// simulation: marked simulated only because of the mode, their capture's
/// `hardware` provenance shows them real at read time; the stored files are
/// left as they are. A capture without a provenance keeps the stored flag.
#[tokio::test]
async fn legacy_hitl_simulated_records_read_as_real_from_hardware_captures() {
    let root = temp_root("legacy-hitl");
    for (i, provenance, real) in [(0, Some("hardware"), true), (1, None, false)] {
        let folder = capture_folder(
            &root,
            &format!("2027-01-2{i}_08-00-00_launch"),
            "hitl",
            true,
        )
        .await;
        let report = recompute_folder_in(&root, &folder, None)
            .await
            .unwrap()
            .unwrap();
        set_provenance(&folder, provenance);
        // The old station's files: the report and the record marked simulated.
        let edit = |path: &Path, f: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            f(&mut v);
            std::fs::write(path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        };
        let flag = serde_json::json!({"code": "simulated", "severity": "info", "message": "HITL or simulator data"});
        edit(&folder.join(REPORT_FILE), &|v| {
            v["simulated"] = true.into();
            v["quality_flags"]
                .as_array_mut()
                .unwrap()
                .push(flag.clone());
        });
        let id = report.archive_id.clone().unwrap();
        let record = root
            .join(crate::fire_archive::DIR)
            .join(&id)
            .join("fire.json");
        edit(&record, &|v| {
            v["simulated"] = true.into();
            v["review"]["exclude_from_fit"] = true.into();
            v["quality_flags"]
                .as_array_mut()
                .unwrap()
                .push(flag.clone());
        });
        let stored = std::fs::read(&record).unwrap();
        let read = read_report(&folder).unwrap();
        assert_eq!(read.simulated, !real, "{provenance:?}");
        assert_eq!(
            read.quality_flags.iter().any(|f| f.code == "simulated"),
            !real
        );
        assert_eq!(find(&root, &report.id).unwrap().simulated, !real);
        let fire = crate::fire_archive::get(&root, &id).unwrap();
        assert_eq!(fire.simulated, !real, "{provenance:?}");
        assert_eq!(
            fire.review.exclude_from_fit, !real,
            "unreviewed: the default exclusion goes too"
        );
        let listed = crate::fire_archive::load_all(&root);
        assert_eq!(listed.iter().find(|r| r.id == id).unwrap().simulated, !real);
        assert_eq!(
            std::fs::read(&record).unwrap(),
            stored,
            "reading never rewrites the record"
        );
        assert!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(folder.join(REPORT_FILE)).unwrap()
            )
            .unwrap()["simulated"]
                == true
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn saved_flight_captures_queue_a_report_in_every_mode() {
    use crate::station_mode::Mode;
    for mode in [
        Mode::TestFire,
        Mode::IntegratedGroundTest,
        Mode::Hitl,
        Mode::Normal,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let folder = PathBuf::from(format!("/tmp/burn-queue-test-{mode:?}"));
        let capture = crate::recording_store::Capture {
            serial: 999_000 + mode as u64,
            kind: if mode == Mode::Hitl {
                EventKind::Hitl
            } else {
                EventKind::Launch
            },
            key: "flight".into(),
            label: "Launch".into(),
            event_start_ms: 0,
            window_start_ms: 0,
            event_end_ms: Some(1),
            post_roll_ms: 0,
            max_end_ms: 1,
            result: None,
            operator: None,
            station_mode: crate::station_mode_switch::mode_id(mode).into(),
            details: serde_json::Value::Null,
            materializing: false,
            provenance: Some("hardware".into()),
        };
        capture_saved(&capture, &folder);
        assert!(RUNTIME.lock().unwrap().queue.contains(&folder), "{mode:?}");
        RUNTIME.lock().unwrap().queue.retain(|f| f != &folder);
    }
    // Other capture kinds never get a burn report.
    let mut other = crate::recording_store::Capture {
        serial: 1,
        kind: EventKind::Fill,
        key: "x".into(),
        label: "Fill".into(),
        event_start_ms: 0,
        window_start_ms: 0,
        event_end_ms: None,
        post_roll_ms: 0,
        max_end_ms: 0,
        result: None,
        operator: None,
        station_mode: "normal".into(),
        details: serde_json::Value::Null,
        materializing: false,
        provenance: None,
    };
    let folder = PathBuf::from("/tmp/burn-queue-test-fill");
    capture_saved(&other, &folder);
    assert!(!RUNTIME.lock().unwrap().queue.contains(&folder));
    other.kind = EventKind::Abort;
    capture_saved(&other, &folder);
    assert!(!RUNTIME.lock().unwrap().queue.contains(&folder));
}

/// The 2026-11-16 fire as a report computed from the committed window (valve open at t = 0).
pub(crate) fn real_fire_report() -> BurnReport {
    let meta = Meta {
        id: "fire".into(),
        capture_id: None,
        capture_label: "fire".into(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    compute(&real_fire_inputs(), meta).unwrap()
}

/// The committed window of the 2026-11-16 fire as report inputs.
pub(crate) fn real_fire_inputs() -> Inputs {
    let t0 = 1_800_000_000_000i64;
    let mut inputs = Inputs {
        valve_open_ms: vec![t0],
        ..Default::default()
    };
    for (name, ty, sender) in [
        ("kg1000_kg", "LOADCELL_WEIGHT_KG", "DAQ"),
        ("kg50_kg", "LOADCELL_50_WEIGHT_KG", "DAQ"),
        ("tank_psi", "PRESSURE_TRANSDUCER_CALIBRATED", "VB"),
    ] {
        for (t, v) in window_channel(name) {
            inputs.push_gs(t0 + (t * 1000.0).round() as i64, ty, sender, &[Some(v)]);
        }
    }
    inputs
}

#[test]
fn reports_keep_the_tank_trace_and_the_hybrid_model_prediction() {
    let r = real_fire_report();
    assert!(
        r.tank_curve.len() > 60,
        "0.1 s tank medians: {}",
        r.tank_curve.len()
    );
    assert!(
        (r.tank_curve[0][1] - 404.0).abs() < 8.0,
        "{:?}",
        r.tank_curve[0]
    );
    if crate::apogee_planner::hybrid::loaded_or_skip().is_none() {
        assert!(r.predicted.is_none(), "no data files, no prediction");
        return;
    }
    let p = r.predicted.as_ref().expect("the model's prediction");
    assert!(
        (p.fill_kg - 5.65).abs() < 0.05 && (p.tank_c + 3.1).abs() < 0.5,
        "{p:?}"
    );
    assert!(
        (p.impulse_ns / 9192.0 - 1.0).abs() < 0.10,
        "{}",
        p.impulse_ns
    );
    assert_eq!(p.tank_curve.len(), p.curve.len());
    assert!(r.chamber_curve.is_empty(), "no chamber PT in this window");
}

/// The GSE procedure's valve self-test opens the main valve minutes before the burn in the same capture: the
/// ignition is the opening the load cells answer, not the first one (firmware-sim test fire, 2026-11-23).
#[test]
fn an_earlier_valve_self_test_opening_is_not_the_ignition() {
    let t0 = 1_800_000_000_000i64;
    let self_test = t0 - 280_000;
    let mut inputs = Inputs {
        valve_open_ms: vec![self_test, t0],
        ..Default::default()
    };
    for i in 0..400 {
        // the fill cell at rest around the self-test, the KG1000 at zero
        inputs.push_gs(
            self_test - 5_000 + i * 25,
            "LOADCELL_50_WEIGHT_KG",
            "DAQ",
            &[Some(5.0)],
        );
        inputs.push_gs(
            self_test - 5_000 + i * 25,
            "LOADCELL_WEIGHT_KG",
            "DAQ",
            &[Some(0.0)],
        );
    }
    for (name, ty, sender) in [
        ("kg1000_kg", "LOADCELL_WEIGHT_KG", "DAQ"),
        ("kg50_kg", "LOADCELL_50_WEIGHT_KG", "DAQ"),
        ("tank_psi", "PRESSURE_TRANSDUCER_CALIBRATED", "VB"),
    ] {
        for (t, v) in window_channel(name) {
            inputs.push_gs(t0 + (t * 1000.0).round() as i64, ty, sender, &[Some(v)]);
        }
    }
    let meta = Meta {
        id: "fire".into(),
        capture_id: None,
        capture_label: "fire".into(),
        mode: "test_fire".into(),
        simulated: true,
        created_ms: 0,
        motor_setup: None,
    };
    let r = compute(&inputs, meta).unwrap();
    assert_eq!(r.ignition_ms, t0);
    assert!(
        (r.total_impulse_ns - real_fire_report().total_impulse_ns).abs() < 1.0,
        "{}",
        r.total_impulse_ns
    );
}

/// The current DAQ SD file (format v4) records the load cells and the chamber PT as volts records with the
/// calibrated value beside them; the merge takes the calibrated kg / psig (firmware sim, 2026-11-24).
#[test]
fn current_daq_volts_records_merge_their_calibrated_values() {
    use super::merge::{Channel, parse_daq_line};
    let kg1000 = "1795494886436,281587,kg1000_v,,3314943,9.48412836e-01,4.01599487e+02,network,,,281587576,1000000,830880";
    let (channel, sample) = parse_daq_line(kg1000).unwrap();
    assert_eq!(channel, Channel::Kg1000);
    assert!((sample.value - 401.599487).abs() < 1e-6);
    assert_eq!(sample.t_ms, 1795494886436);
    let kg50 = "1795494876039,271190,kg50_v,,739536,2.11582959e-01,4.95847273e+00,network,,,271190678,1000000,794388";
    assert_eq!(parse_daq_line(kg50).unwrap().0, Channel::Kg50);
    let chamber = "1795494876039,271190,chamber_pressure_v,,0,0,3.5e+02,network,2.5e+01,305652,271190096,1000000,794384";
    let (channel, sample) = parse_daq_line(chamber).unwrap();
    assert_eq!((channel, sample.value), (Channel::Chamber, 350.0));
    // an over-range bin keeps its marker; a local-clock row is not merged
    assert!(
        parse_daq_line("1,1,kg1000_v,,0,inf,inf,network,,,1,1000000,1")
            .unwrap()
            .1
            .value
            .is_infinite()
    );
    assert!(parse_daq_line("1,1,kg1000_v,,0,0.2,10,local,,,1,1000000,1").is_none());
}

#[test]
fn no_burn_means_no_report() {
    let mut inputs = Inputs::default();
    for i in 0..400 {
        inputs.push_gs(T0 + i * 25, "LOADCELL_50_WEIGHT_KG", "DAQ", &[Some(5.0)]);
        inputs.push_gs(T0 + i * 25, "LOADCELL_WEIGHT_KG", "DAQ", &[Some(0.0)]);
    }
    let meta = Meta {
        id: "x".into(),
        capture_id: None,
        capture_label: "x".into(),
        mode: "normal".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    assert!(compute(&inputs, meta).is_err());
}

#[test]
fn kg50_floor_ignores_the_burnt_out_hanging_level() {
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -32.0,
        gap_s: 0.04,
        hz: 200.0,
    };
    let profile = |t: f64| if (0.1..5.0).contains(&t) { 2000.0 } else { 0.0 };
    let (_, k50, _) = burn(&stand, profile);
    let (floor, flat_s) = thrust::kg50_floor_for_test(&k50, 8.0, 2.0);
    assert_eq!(floor, -32.0);
    assert!(flat_s > 4.0, "{flat_s}");
}

#[test]
fn firmware_sim_captures_are_simulated_in_any_mode() {
    let mut m = manifest(
        "2027-01-01_08-00-00_launch",
        "test_fire",
        serde_json::Value::Null,
    );
    assert!(!meta_for(&m, "f", 0).simulated || crate::flight_sim_runtime::enabled());
    m.provenance = Some("firmware_sim".into());
    assert!(meta_for(&m, "f", 0).simulated);
    m.provenance = Some("hardware".into());
    m.simulated = true;
    assert!(meta_for(&m, "f", 0).simulated);
}

/// The real fire with KG1000 over range: a 0.3 s stretch inside the burn is
/// a reported gap (impulse lower bound, no Inf integrated); one or two
/// samples within 5 ms are bridged; an over-range SD value is a marker.
#[test]
fn over_range_thrust_samples_are_bridged_or_reported_never_integrated() {
    let t0 = 1_800_000_000_000i64;
    let build = |over: &dyn Fn(f64) -> bool| {
        let mut inputs = Inputs {
            valve_open_ms: vec![t0],
            ..Default::default()
        };
        for (name, ty, sender) in [
            ("kg1000_kg", "LOADCELL_WEIGHT_KG", "DAQ"),
            ("kg50_kg", "LOADCELL_50_WEIGHT_KG", "DAQ"),
            ("tank_psi", "PRESSURE_TRANSDUCER_CALIBRATED", "VB"),
        ] {
            for (t, v) in window_channel(name) {
                let v = if name == "kg1000_kg" && over(t) {
                    f64::INFINITY
                } else {
                    v
                };
                inputs.push_gs(t0 + (t * 1000.0).round() as i64, ty, sender, &[Some(v)]);
            }
        }
        let meta = Meta {
            id: "fire".into(),
            capture_id: None,
            capture_label: "fire".into(),
            mode: "test_fire".into(),
            simulated: false,
            created_ms: 0,
            motor_setup: None,
        };
        compute(&inputs, meta).unwrap()
    };
    let clean = build(&|_| false);
    assert!(!clean.impulse_lower_bound && clean.over_range_gap_s == 0.0);
    let gap = build(&|t| (1.0..1.3).contains(&t));
    assert!(gap.impulse_lower_bound);
    assert!(
        gap.over_range_gap_s > 0.2 && gap.over_range_gap_s < 0.35,
        "{}",
        gap.over_range_gap_s
    );
    assert!(gap.total_impulse_ns.is_finite() && gap.peak_thrust_n.is_finite());
    let flag = gap
        .quality_flags
        .iter()
        .find(|f| f.code == "kg1000_over_range")
        .expect("gap flag");
    assert_eq!(flag.severity, "bad");
    assert!(flag.message.contains("lower bound"), "{}", flag.message);
    assert!(gap.flags.contains(&"kg1000_over_range".to_string()));
    // Gap detection on its own: two samples 1 ms apart are bridged, three are not.
    let s = |t_ms: i64, value: f64| Sample {
        t_ms,
        value,
        source: Source::DaqSd,
    };
    let gaps = over_range_gaps(&[
        s(0, 1.0),
        s(1, f64::INFINITY),
        s(2, f64::INFINITY),
        s(3, 1.0),
        s(10, f64::NEG_INFINITY),
        s(11, f64::NEG_INFINITY),
        s(12, f64::NEG_INFINITY),
        s(13, 1.0),
    ]);
    assert_eq!(gaps.len(), 2);
    assert!(gaps[0].bridged() && !gaps[0].low);
    assert!(!gaps[1].bridged() && gaps[1].low);
    assert!(
        !OverRangeGap {
            start_ms: 0,
            end_ms: 6,
            samples: 2,
            low: false
        }
        .bridged(),
        "longer than 5 ms"
    );
    // An over-range DAQ SD value is kept as the marker, not skipped.
    let (_, sample) =
        merge::parse_daq_line("1794877195300,1234,kg1000_network,inf,,,inf,network,,,1234,1000,9")
            .unwrap();
    assert!(sample.value.is_infinite() && sample.value > 0.0);
}

/// An HTFP launch file (docs/integration/external-board-sd-format.md) at
/// 200 Hz: the stand's load cells as volts records plus the tank PT, or with
/// `chamber` its PT as the chamber PT (`pressure_role=chamber`).
fn add_htfp_file(folder: &Path, m: &mut Manifest, stand: &Stand, tank: bool, disabled: bool) {
    add_htfp_file_with(folder, m, stand, tank, disabled, false);
}

fn add_htfp_file_with(
    folder: &Path,
    m: &mut Manifest,
    stand: &Stand,
    tank: bool,
    disabled: bool,
    chamber: bool,
) {
    let fast = Stand {
        hz: 200.0,
        ..*stand
    };
    let (k1k, k50, _) = burn(
        &fast,
        |t: f64| {
            if (0.1..5.0).contains(&t) { 2200.0 } else { 0.0 }
        },
    );
    let dir = folder
        .join(crate::recording_store::board_sd::BOARD_SD_DIR)
        .join("HTFP");
    std::fs::create_dir_all(&dir).unwrap();
    let mut csv = format!(
        "{}\n# seds-sd,format=external,version=1,board=HTFP{}\n",
        crate::board_upload::SD_CSV_HEADER,
        match (disabled, chamber) {
            (_, true) => ",pressure_role=chamber",
            (true, false) => ",tank_pressure_disabled=1",
            _ => "",
        }
    );
    let mut seq = 0;
    for ((t, f), (_, r)) in k1k.iter().zip(&k50).filter(|((t, _), _)| *t <= 10.0) {
        let ms = T0 + (t * 1000.0).round() as i64;
        let mut row = |sensor: &str, v: f64| {
            csv.push_str(&format!(
                "{ms},{ms},{sensor},{v},,{},{v},network,,,{ms},1000,{seq}\n",
                v / 400.0
            ));
            seq += 1;
        };
        row("kg1000_v", *f);
        row("kg50_v", *r);
        if tank {
            // 700 psig falling to 300 through the burn.
            row("tank_pressure_v", 700.0 - 80.0 * t.clamp(0.0, 5.0));
        }
        if chamber {
            // 350 psig through the burn.
            row(
                "chamber_pressure_v",
                if (0.1..5.0).contains(t) { 350.0 } else { 2.0 },
            );
        }
    }
    std::fs::write(dir.join("HTFP_LAUNCH_0001.CSV"), &csv).unwrap();
    m.board_sd
        .push(crate::recording_store::board_sd::BoardSdEntry {
            board: "HTFP".into(),
            file: "HTFP_LAUNCH_0001.CSV".into(),
            bytes: csv.len() as u64,
            sha256: "h".into(),
            data_from_ms: T0 - 5_000,
            data_to_ms: T0 + 10_000,
            rows: seq,
            matched_by: "utc_window".into(),
            source: "upload".into(),
            lead_up_file: None,
            lead_up_from_ms: None,
            lead_up_rows: 0,
            link: None,
            sd_format: crate::recording_store::board_sd::parse_sd_format_line(
                csv.lines().nth(1).unwrap(),
            ),
            relay: None,
            igt_dataset: None,
        });
}

#[tokio::test]
async fn an_htfp_file_makes_the_report_final_and_its_tank_pt_replaces_a_flat_valve_board_pt() {
    let root = temp_root("htfp");
    let folder = capture_folder(&root, "2027-01-15_09-00-00_launch", "test_fire", false).await;
    let mut m = crate::recording_store::read_manifest(&folder).unwrap();
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: 40.0,
    };
    add_htfp_file(&folder, &mut m, &stand, true, false);
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.status, Status::Final);
    assert!(report.coverage.htfp_sd && report.coverage.htfp_rows > 1000);
    assert!(!report.coverage.daq_sd);
    assert!(
        !report
            .quality_flags
            .iter()
            .any(|f| f.code == "telemetry_only"),
        "the HTFP file is a board SD source"
    );
    let truth = 2200.0 * 4.9;
    assert!(
        (report.total_impulse_ns - truth).abs() / truth < 0.05,
        "{}",
        report.total_impulse_ns
    );
    // The capture's Valve Board PT reads a constant 400 psi: flat, so the
    // HTFP's tank PT is used and the Valve Board's stays the secondary trace.
    let source = report.tank_pressure_source.clone().unwrap();
    assert_eq!(source.source, "htfp");
    assert_eq!(source.valve_board, tank_source::Health::Flat);
    assert_eq!(source.htfp, tank_source::Health::Healthy);
    assert_eq!(source.secondary.as_deref(), Some("valve_board"));
    assert!(source.reason.contains("flat"), "{}", source.reason);
    assert_eq!(report.tank_psi_at_ignition, Some(700.0));
    assert!(report.tank_secondary_curve.iter().all(|[_, p]| *p == 400.0));
    assert!(!report.tank_secondary_curve.is_empty());
    assert!(
        report
            .quality_flags
            .iter()
            .any(|f| f.code == "tank_pt_htfp")
    );
    // The capture says so too.
    let m = crate::recording_store::read_manifest(&folder).unwrap();
    assert_eq!(m.details["tank_pressure_source"]["source"], "htfp");
    assert_eq!(m.details["trigger_flight_state"], 7, "other details kept");
}

#[tokio::test]
async fn an_htfp_file_with_its_tank_pt_off_leaves_the_valve_board_pt_without_a_fault() {
    let root = temp_root("htfp-off");
    let folder = capture_folder(&root, "2027-01-15_10-00-00_launch", "test_fire", false).await;
    let mut m = crate::recording_store::read_manifest(&folder).unwrap();
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: 40.0,
    };
    add_htfp_file(&folder, &mut m, &stand, false, true);
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    let source = report.tank_pressure_source.unwrap();
    assert_eq!(source.source, "valve_board");
    assert_eq!(source.htfp, tank_source::Health::DisabledAtSource);
    assert_eq!(source.secondary, None);
    assert!(report.tank_secondary_curve.is_empty());
    assert_eq!(report.status, Status::Final);
}

#[test]
fn the_tank_source_is_the_healthy_valve_board_pt_else_the_htfp_never_both() {
    use tank_source::{Health, select};
    let falling = |from: f64| -> Vec<(f64, f64)> {
        (-30..60)
            .map(|i| {
                let t = i as f64 * 0.1;
                (t, from - 60.0 * t.clamp(0.0, 5.0))
            })
            .collect()
    };
    let vb = falling(720.0);
    let htfp = falling(700.0);
    let both = select(&vb, &htfp, 0, false, 5.0);
    assert_eq!(
        (both.source.as_str(), both.secondary.as_deref()),
        ("valve_board", Some("htfp"))
    );
    // A sensor fault report in the fire window: the HTFP.
    let faulted = select(&vb, &htfp, 1, false, 5.0);
    assert_eq!(
        (faulted.source.as_str(), faulted.valve_board),
        ("htfp", Health::SensorFault)
    );
    // Floating (0 with spikes) and railed (2000 psi) Valve Board PTs.
    let floating: Vec<(f64, f64)> = vb
        .iter()
        .enumerate()
        .map(|(i, (t, _))| (*t, if i % 9 == 0 { 1500.0 } else { 0.3 }))
        .collect();
    assert_eq!(
        select(&floating, &htfp, 0, false, 5.0).valve_board,
        Health::Floating
    );
    let railed: Vec<(f64, f64)> = vb.iter().map(|(t, _)| (*t, 2000.0)).collect();
    let r = select(&railed, &htfp, 0, false, 5.0);
    assert_eq!((r.source.as_str(), r.valve_board), ("htfp", Health::Railed));
    // No HTFP tank: the Valve Board PT even when suspect, said so.
    let alone = select(&railed, &[], 0, true, 5.0);
    assert_eq!(alone.source, "valve_board");
    assert!(alone.reason.contains("suspect"));
    assert!(alone.tank_pt_suspect && !both.tank_pt_suspect);
    // Neither.
    assert_eq!(select(&[], &[], 0, false, 5.0).source, "none");
    // No Valve Board data at all: the HTFP, no secondary.
    let only = select(&[], &htfp, 0, false, 5.0);
    assert_eq!((only.source.as_str(), only.secondary), ("htfp", None));
}

#[test]
fn flat_needs_the_burn_and_a_full_tank_and_floating_needs_the_minutes_before_t0() {
    use crate::tank_source::{Health, assess};
    // A quiet PT repeating itself at rest is not flat; the same through the
    // burn is.
    let steady = |until: f64, value: f64| -> Vec<(f64, f64)> {
        (-15..=60)
            .map(|i| i as f64 * 0.1)
            .map(|t| (t, if t < until { value } else { 700.0 - 60.0 * t }))
            .collect()
    };
    assert_eq!(assess(&steady(0.0, 700.0), 5.0), Health::Healthy);
    assert_eq!(assess(&steady(9.0, 700.0), 5.0), Health::Flat);
    // A drained tank reading a constant 0 after the burn is not flat (and
    // not floating: that is judged before T0 only).
    let drained: Vec<(f64, f64)> = (-15..=60)
        .map(|i| i as f64 * 0.1)
        .map(|t| {
            (
                t,
                if t < 2.0 {
                    700.0 - 300.0 * t.max(0.0)
                } else {
                    0.0
                },
            )
        })
        .collect();
    assert_eq!(assess(&drained, 2.0), Health::Healthy);
    // A gap over 1 s inside the judged window: absent.
    let gappy: Vec<(f64, f64)> = steady(0.0, 700.0)
        .into_iter()
        .filter(|(t, _)| !(1.0..2.5).contains(t))
        .collect();
    assert_eq!(assess(&gappy, 5.0), Health::Absent);
}

#[test]
fn twenty_psi_of_noise_is_neither_floating_nor_flat() {
    use crate::tank_source::{Health, assess};
    // The Valve Board PT's noise: up to ±20 psi, connected or floating.
    let noise = |i: i32| ((i * 37).rem_euclid(41) - 20) as f64;
    let at = |f: &dyn Fn(f64) -> f64| -> Vec<(f64, f64)> {
        (-15..=60)
            .map(|i| (i as f64 * 0.1, f(i as f64 * 0.1) + noise(i)))
            .collect()
    };
    // Connected, the tank full and draining: healthy.
    assert_eq!(
        assess(&at(&|t| 700.0 - 60.0 * t.clamp(0.0, 5.0)), 5.0),
        Health::Healthy
    );
    // Connected, the tank full and a constant pressure through the burn
    // (a stuck regulator, say): noisy, so not flat.
    assert_eq!(assess(&at(&|_| 700.0), 5.0), Health::Healthy);
    // A connected PT reading 50 psi before T0 is above the floating margin.
    assert_eq!(assess(&at(&|_| 50.0), 5.0), Health::Healthy);
    // Floating: about 0 ± 20 psi before T0.
    assert_eq!(assess(&at(&|_| 0.0), 5.0), Health::Floating);
}

#[test]
fn reference_window_is_the_live_load_reference_window() {
    let pre = super::thrust::Config::default().pre_window;
    let window = crate::thrust_load::REFERENCE_WINDOW_MS;
    assert_eq!((window.0 as f64 / 1000.0, window.1 as f64 / 1000.0), pre);
}

/// An HTFP file in the chamber role: its PT is the fire's chamber PT when the
/// DAQ has none (and no tank PT candidate); the DAQ's chamber PT, when it
/// reads, is used before it and the HTFP's is the secondary trace.
#[tokio::test]
async fn an_htfp_chamber_pt_is_the_chamber_source_when_the_daq_has_none() {
    let root = temp_root("htfp-chamber");
    let folder = capture_folder(&root, "2027-01-15_11-00-00_launch", "test_fire", false).await;
    let mut m = crate::recording_store::read_manifest(&folder).unwrap();
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: 40.0,
    };
    add_htfp_file_with(&folder, &mut m, &stand, false, false, true);
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let report = recompute_folder_in(&root, &folder, Some(700.0))
        .await
        .unwrap()
        .unwrap();
    let source = report.chamber_pressure_source.clone().unwrap();
    assert_eq!(source.source, "htfp", "{}", source.reason);
    assert_eq!(source.daq, crate::chamber_source::Health::Absent);
    assert_eq!(source.htfp, crate::chamber_source::Health::Healthy);
    assert_eq!(source.secondary, None);
    let chamber = report.chamber.clone().unwrap();
    assert!(chamber.valid && chamber.peak_psi == 350.0, "{chamber:?}");
    assert!(report.chamber_curve.iter().any(|[_, p]| *p == 350.0));
    assert!(report.chamber_secondary_curve.is_empty());
    assert!(
        report
            .quality_flags
            .iter()
            .any(|f| f.code == "chamber_pt_htfp" && f.severity == "info")
    );
    // The HTFP is no tank PT candidate in this role, never a fault.
    let tank = report.tank_pressure_source.clone().unwrap();
    assert_eq!(tank.htfp, tank_source::Health::DisabledAtSource);
    assert_eq!(report.status, Status::Final);
    assert!(report.coverage.htfp_rows > 1000);
    let m = crate::recording_store::read_manifest(&folder).unwrap();
    assert_eq!(m.details["chamber_pressure_source"]["source"], "htfp");

    // With the DAQ's chamber PT reading the burn, the DAQ's is used.
    let mut inputs = Inputs::default();
    let mut daq = Vec::new();
    for i in -400..800 {
        let t_ms = T0 + i * 10;
        let t = i as f64 / 100.0;
        daq.push((
            Channel::Chamber,
            Sample {
                t_ms,
                value: if (0.1..5.0).contains(&t) { 300.0 } else { 1.0 },
                source: Source::DaqSd,
            },
        ));
    }
    let folder_rows = external_rows(&folder, &m);
    assert_eq!(folder_rows.1, crate::chamber_source::PressureRole::Chamber);
    inputs.merge_daq(daq);
    inputs.merge_external(folder_rows.0, folder_rows.1);
    let (k1k, k50, _) = burn(
        &stand,
        |t: f64| {
            if (0.1..5.0).contains(&t) { 2200.0 } else { 0.0 }
        },
    );
    for ((t, f), (_, r)) in k1k.iter().zip(&k50) {
        let ms = T0 + (t * 1000.0).round() as i64;
        inputs.push_gs(ms, "LOADCELL_WEIGHT_KG", "DAQ", &[Some(*f)]);
        inputs.push_gs(ms, "LOADCELL_50_WEIGHT_KG", "DAQ", &[Some(*r)]);
    }
    let meta = Meta {
        id: "x".into(),
        capture_id: None,
        capture_label: "fire".into(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    let report = compute(&inputs, meta).unwrap();
    let source = report.chamber_pressure_source.unwrap();
    assert_eq!(
        (source.source.as_str(), source.secondary.as_deref()),
        ("daq", Some("htfp")),
        "{}",
        source.reason
    );
    assert_eq!(report.chamber.unwrap().peak_psi, 300.0);
    assert!(
        report
            .chamber_secondary_curve
            .iter()
            .any(|[_, p]| *p == 350.0)
    );
}

static SLOW_COMPUTE_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A report computation as slow as a FlightForge run near its timeout.
fn slow_compute(_: &Inputs, _: Meta) -> Result<BurnReport, String> {
    std::thread::sleep(std::time::Duration::from_millis(1500));
    SLOW_COMPUTE_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
    Err("synthetic slow computation".into())
}

#[tokio::test]
async fn the_live_report_is_computed_off_the_capture_task() {
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    crate::recording_store::begin(
        &state,
        crate::recording_store::BeginRequest {
            kind: EventKind::Hitl,
            key: "off-task",
            label: "Off-task test",
            operator: None,
            details: json!({}),
        },
    );
    assert!(!state.recording_store.captures().is_empty());
    let started = std::time::Instant::now();
    store::live_tick(&state, i64::MAX / 4, slow_compute);
    // The capture task goes on to run_due and persist_pending at once.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert!(!SLOW_COMPUTE_DONE.load(std::sync::atomic::Ordering::SeqCst));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !SLOW_COMPUTE_DONE.load(std::sync::atomic::Ordering::SeqCst)
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(SLOW_COMPUTE_DONE.load(std::sync::atomic::Ordering::SeqCst));
}
