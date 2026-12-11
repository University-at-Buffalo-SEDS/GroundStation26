//! Board SD launch files: merged with captures, standing in for the DAQ
//! chamber PT, and fire archive thrust curves.
use super::*;

/// A test-fire capture merged with its DAQ SD launch file and lead-up on
/// network time; the SD rows keep a sender of their own. The SD files replay
/// alone too, and the burn report's thrust curve is the overlay.
#[tokio::test]
async fn capture_merges_board_sd_on_network_time_and_overlays_the_burn_report() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let tf = mode_row("test_fire", "hardware", false, false);
    write_segment(
        &h.root,
        T0 - 30_000,
        &[
            (T0 - 30_000, "GS", "GS_STATION_MODE", None, Some(&tf)),
            (
                T0 + 1_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[10.0]"),
                None,
            ),
            (
                T0 + 2_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[400.0]"),
                None,
            ),
        ],
    )
    .await;
    let saved = materialize(
        &h.root,
        &capture(EventKind::Launch, "test_fire", "hardware", T0, T0 + 3_000),
        T0 + 30_000,
    )
    .await
    .unwrap();
    {
        let db = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            saved.folder.join(CAPTURE_FILE).display()
        ))
        .await
        .unwrap();
        sqlx::query("INSERT INTO alerts(timestamp_ms,severity,message) VALUES(?,'critical','Chamber pressure high')").bind(T0 + 1_200).execute(&db).await.unwrap();
        db.close().await;
    }
    let daq = |t: i64, sensor: &str, v: f64, clock: &str| {
        format!(
            "{t},{},{sensor},{v},,,,{clock},,,{},1000000,{}",
            t - T0 + 5_000,
            (t - T0 + 5_000) * 1000,
            t - T0
        )
    };
    let launch = vec![
        daq(T0 + 1_000, "kg1000_network", 11.0, "network"),
        daq(T0 + 1_001, "kg1000_network", 12.0, "network"),
        daq(
            T0 + 1_500,
            "chamber_pressure_raw_volts_psi",
            350.0,
            "network",
        ),
        daq(T0 + 1_600, "board_temperature", 31.5, "network"),
        daq(5, "kg1000_network", 99.0, "local"),
    ];
    let lead = vec![daq(T0 - 2_000, "kg1000_network", 0.5, "network")];
    attach_board_file(
        &saved.folder,
        "DAQ",
        "DAQ_LAUNCH_0001.CSV",
        &launch,
        Some(("DAQ_LAUNCH_0001.CSV.leadup.csv", &lead)),
    );
    // The station's saved burn report beside the capture.
    std::fs::write(saved.folder.join(crate::burn_report::REPORT_FILE), json!({
        "id": "launch.x", "capture_id": saved.id, "capture_label": "x", "status": "final", "simulated": false,
        "mode": "test_fire", "created_ms": T0, "ignition_ms": T0 + 1_000, "ignition_source": "main_valve",
        "total_impulse_ns": 1000.0, "burn_time_s": 1.0, "peak_thrust_n": 2000.0, "average_thrust_n": 1000.0,
        "impulse_sigma_ns": 10.0, "flags": [], "curve": [[0.0, 0.0], [0.5, 2000.0], [1.0, 0.0]],
        "propellant_consumed_kg": null, "isp_s": null, "fill_at_ignition_kg": null, "fill_after_kg": null,
        "tank_psi_at_ignition": null, "chamber": null, "coverage": {"daq_sd": true, "gs_telemetry": true, "daq_rows": 3, "gs_rows": 2},
        "quality_flags": [], "kg1000_impulse_ns": 0.0, "kg50_term_ns": 0.0, "startup_fill_impulse_ns": 0.0, "archive_id": null
    }).to_string()).unwrap();

    let merged = format!("merge-sd.{}", saved.id);
    let ctx = h.context(&merged).await;
    assert_eq!(
        (ctx["source_kind"].as_str(), ctx["recorded_mode"].as_str()),
        (Some("merge_sd"), Some("test_fire"))
    );
    assert_eq!(ctx["board_sd"][0]["file"], "DAQ_LAUNCH_0001.CSV");
    assert_eq!(ctx["burn_report"]["status"], "final");
    let rows = h
        .rows(
            &merged,
            &[
                "LOADCELL_WEIGHT_KG",
                "COMBUSTION_CHAMBER_PRESSURE",
                "DAQ_SD_BOARD_TEMPERATURE",
            ],
        )
        .await;
    let series = |sender: &str, ty: &str| -> Vec<(i64, f64)> {
        let mut v: Vec<(i64, f64)> = rows
            .iter()
            .filter(|r| r["sender_id"] == sender && r["data_type"] == ty)
            .map(|r| {
                (
                    r["timestamp_ms"].as_i64().unwrap(),
                    r["values"][0].as_f64().unwrap(),
                )
            })
            .collect();
        v.sort_by_key(|p| p.0);
        v
    };
    assert_eq!(
        series("DAQ", "LOADCELL_WEIGHT_KG"),
        vec![(T0 + 1_000, 10.0), (T0 + 2_000, 400.0)],
        "telemetry kept as recorded"
    );
    assert_eq!(
        series("DAQ_SD", "LOADCELL_WEIGHT_KG"),
        vec![(T0 - 2_000, 0.5), (T0 + 1_000, 11.0), (T0 + 1_001, 12.0)],
        "SD lead-up and launch rows on network time; local-clock rows skipped"
    );
    assert_eq!(
        series("DAQ_SD", "COMBUSTION_CHAMBER_PRESSURE"),
        vec![(T0 + 1_500, 350.0)]
    );
    assert_eq!(
        series("DAQ_SD", "DAQ_SD_BOARD_TEMPERATURE"),
        vec![(T0 + 1_600, 31.5)]
    );

    // The SD files alone, still in the capture's recorded mode.
    let alone = format!("sd-only.{}", saved.id);
    let ctx = h.context(&alone).await;
    assert_eq!(ctx["recorded_mode"], "test_fire");
    let rows = h.rows(&alone, &["LOADCELL_WEIGHT_KG"]).await;
    assert!(
        !rows.is_empty() && rows.iter().all(|r| r["sender_id"] == "DAQ_SD"),
        "{rows:?}"
    );

    // The thrust overlay on absolute network time, for the capture and its merges.
    for id in [saved.id.as_str(), merged.as_str(), alone.as_str()] {
        let overlay = h
            .ok(&format!("/api/recordings/{}/replay/overlays", enc(id)))
            .await;
        assert_eq!(overlay["thrust"]["source"], "burn_report", "{id}");
        assert_eq!(
            overlay["thrust"]["points"][1],
            json!([T0 + 1_500, 2000.0]),
            "{id}"
        );
    }
    // Recorded alerts come back labelled as recorded history.
    for id in [saved.id.as_str(), merged.as_str()] {
        let alerts = h
            .ok(&format!("/api/recordings/{}/replay/alerts", enc(id)))
            .await;
        assert_eq!(
            alerts["alerts"],
            json!([{"timestamp_ms": T0 + 1_200, "severity": "critical", "message": "Chamber pressure high", "recorded": true}]),
            "{id}"
        );
    }
    // A capture without board SD files has nothing to replay alone.
    let other = materialize(
        &h.root,
        &capture(EventKind::Manual, "test_fire", "hardware", T0, T0 + 1_000),
        T0 + 30_000,
    )
    .await
    .unwrap();
    assert_eq!(
        h.get(&format!(
            "/api/recordings/sd-only.{}/replay",
            enc(&other.id)
        ))
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

/// A fire archive entry replays its thrust curve (its capture is gone) in the
/// test fire view, with the curve as the overlay.
/// TEMPORARY (htfp_chamber_feed): an HTFP launch file's chamber rows also
/// replay as COMBUSTION_CHAMBER_PRESSURE (sender HTFP_SD) while the replay
/// holds no DAQ chamber reading; never beside the DAQ's.
#[tokio::test]
async fn htfp_sd_chamber_rows_stand_in_for_the_daq_chamber_pt_only_without_it() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let tf = mode_row("test_fire", "hardware", false, false);
    write_segment(
        &h.root,
        T0 - 30_000,
        &[
            (T0 - 30_000, "GS", "GS_STATION_MODE", None, Some(&tf)),
            (
                T0 + 1_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[10.0]"),
                None,
            ),
            // A fed live row (the HTFP's, marked) is no DAQ reading.
            (
                T0 + 1_100,
                "DAQ",
                "COMBUSTION_CHAMBER_PRESSURE",
                Some("[349.0]"),
                Some(crate::htfp_chamber_feed::PAYLOAD),
            ),
        ],
    )
    .await;
    let saved = materialize(
        &h.root,
        &capture(EventKind::Launch, "test_fire", "hardware", T0, T0 + 3_000),
        T0 + 30_000,
    )
    .await
    .unwrap();
    let line = |t: i64, sensor: &str, v: f64| {
        format!(
            "{t},{},{sensor},{v},,,,network,,,{},1000000,{}",
            t - T0 + 5_000,
            (t - T0 + 5_000) * 1000,
            t - T0
        )
    };
    attach_board_file(
        &saved.folder,
        "HTFP",
        "HTFP_LAUNCH_0001.CSV",
        &[
            line(T0 + 1_500, "chamber_pressure_v", 350.0),
            line(T0 + 1_520, "chamber_pressure_v", 351.0),
            line(T0 + 1_520, "kg1000_v", 5.0),
        ],
        None,
    );
    let merged = format!("merge-sd.{}", saved.id);
    let series = |rows: &[Value], sender: &str| -> Vec<(i64, f64)> {
        let mut v: Vec<(i64, f64)> = rows
            .iter()
            .filter(|r| r["sender_id"] == sender && r["data_type"] == "COMBUSTION_CHAMBER_PRESSURE")
            .map(|r| {
                (
                    r["timestamp_ms"].as_i64().unwrap(),
                    r["values"][0].as_f64().unwrap(),
                )
            })
            .collect();
        v.sort_by_key(|p| p.0);
        v
    };
    let rows = h
        .rows(
            &merged,
            &["COMBUSTION_CHAMBER_PRESSURE", "HTFP_SD_CHAMBER_PRESSURE_V"],
        )
        .await;
    assert_eq!(
        series(&rows, "HTFP_SD"),
        vec![(T0 + 1_500, 350.0), (T0 + 1_520, 351.0)]
    );
    assert_eq!(series(&rows, "DAQ"), vec![(T0 + 1_100, 349.0)]);
    assert_eq!(
        rows.iter()
            .filter(|r| r["data_type"] == "HTFP_SD_CHAMBER_PRESSURE_V")
            .count(),
        2,
        "the HTFP's own rows stay"
    );
    // With the DAQ's chamber PT in the replay (its SD file): not fed.
    attach_board_file(
        &saved.folder,
        "DAQ",
        "DAQ_LAUNCH_0001.CSV",
        &[line(T0 + 1_500, "chamber_pressure_v", 340.0)],
        None,
    );
    sources::clear_cache().await;
    let rows = h.rows(&merged, &["COMBUSTION_CHAMBER_PRESSURE"]).await;
    assert!(series(&rows, "HTFP_SD").is_empty());
    assert_eq!(series(&rows, "DAQ_SD"), vec![(T0 + 1_500, 340.0)]);
}

#[tokio::test]
async fn fire_archive_entry_replays_its_thrust_curve() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let dir = h
        .root
        .join(crate::fire_archive::DIR)
        .join("fire-2026-11-16");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fire.json"), json!({"id": "fire-2026-11-16", "label": "Static fire", "date": "2026-11-16", "source": "seed",
        "capture_id": "event.launch.gone.db", "peak_thrust_n": 2100.0, "impulse_ns": 4000.0}).to_string()).unwrap();
    std::fs::write(
        dir.join("thrust.csv"),
        "t_s,thrust_n\n0.0,0.0\n0.5,2100.0\n1.0,10.0\n",
    )
    .unwrap();
    let ctx = h.context("fire.fire-2026-11-16").await;
    assert_eq!(
        (ctx["source_kind"].as_str(), ctx["default_view"].as_str()),
        (Some("fire"), Some("test_fire"))
    );
    let rows = h
        .rows("fire.fire-2026-11-16", &[sources::THRUST_TYPE])
        .await;
    let thrust: Vec<f64> = rows
        .iter()
        .map(|r| r["values"][0].as_f64().unwrap())
        .collect();
    assert_eq!(thrust, vec![0.0, 2100.0, 10.0]);
    let midnight: i64 = 1_794_787_200_000; // 2026-11-16T00:00Z
    assert_eq!(rows[1]["timestamp_ms"], midnight + 500);
    let overlay = h
        .ok("/api/recordings/fire.fire-2026-11-16/replay/overlays")
        .await;
    assert_eq!(overlay["thrust"]["source"], "fire_archive");
    assert_eq!(overlay["fire_archive"][0]["id"], "fire-2026-11-16");
    assert_eq!(
        h.get("/api/recordings/fire.nope/replay").await.0,
        StatusCode::NOT_FOUND
    );
}
