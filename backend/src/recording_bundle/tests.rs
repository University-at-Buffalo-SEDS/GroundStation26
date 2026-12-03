use super::*;

/// Sizes for a realistic ten-minute capture (about 150,000 rows at
/// flight rates). Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn realistic_capture_bundle_size() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    let id = "groundstation_recording_2026-01-02_00-00-00_000.db";
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    let mut rows = 0usize;
    for ms in (0..600_000i64).step_by(10) {
        let t = ms as f64 / 1000.0;
        let put =
            |sender: &str, ty: &str, values: String| (sender.to_owned(), ty.to_owned(), values);
        let mut batch = vec![put(
            "FC",
            "ACCEL_DATA",
            format!(
                "[{:.3},{:.3},{:.3}]",
                t.sin(),
                t.cos(),
                9.81 + (t * 3.0).sin()
            ),
        )];
        if ms % 20 == 0 {
            batch.push(put(
                "DAQ",
                "LOADCELL_50_WEIGHT_KG",
                format!("[{:.3}]", 10.0 * (t / 600.0)),
            ));
            batch.push(put(
                "VB",
                "OX_TANK_PRESSURE",
                format!("[{:.1}]", 700.0 + 10.0 * t.sin()),
            ));
            batch.push(put(
                "FC",
                "BAROMETER_DATA",
                format!("[{:.1},{:.1},{:.1}]", 100.0 * t, 90000.0 - t, 25.0),
            ));
        }
        if ms % 200 == 0 {
            batch.push(put(
                "FC",
                "GPS_DATA",
                format!(
                    "[{:.7},{:.7},{:.1}]",
                    31.758 + t * 1e-5,
                    -102.046 + t * 1e-5,
                    900.0 + t
                ),
            ));
        }
        if ms % 1000 == 0 {
            batch.push(put("VB", "VALVE_STATE", "[0,1,0,0,0,0,1]".into()));
            batch.push(put(
                "PB",
                "BATTERY_VOLTAGE",
                format!("[{:.2}]", 7.9 - t * 1e-4),
            ));
        }
        for (sender, ty, values) in batch {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(?,?,?,?,'[]')")
                .bind(1_767_225_600_000 + ms).bind(sender).bind(ty).bind(values).execute(&mut *tx).await.unwrap();
            rows += 1;
        }
    }
    tx.commit().await.unwrap();
    let headers = HeaderMap::new();
    let started = std::time::Instant::now();
    let bundle = build(state, &headers, id, &Options::default(), 0)
        .await
        .unwrap();
    let db_bytes = std::fs::metadata(root.0.join(id))
        .map(|m| m.len())
        .unwrap_or(0);
    println!(
        "realistic_capture_bundle_size: {rows} rows, recording db {db_bytes} bytes, bundle {} bytes, built in {:?}",
        bundle.len(),
        started.elapsed()
    );
    assert!(bundle.len() < 64 << 20);
}

#[test]
fn options_read_the_documented_query() {
    let parse = |q: &str| {
        axum::extract::Query::<Options>::try_from_uri(&format!("/x?{q}").parse().unwrap())
            .map(|o| o.0)
    };
    let o =
        parse("tiles=1&tiles_max_mb=4&video=1&video_max_mb=48&voice=true&voice_max_mb=2").unwrap();
    assert!(o.tiles && o.video && o.voice);
    assert_eq!(
        (o.tiles_max_mb, o.video_max_mb, o.voice_max_mb),
        (Some(4), Some(48), Some(2))
    );
    let o = parse("video=0").unwrap();
    assert!(!o.video && !o.voice && !o.tiles && o.media_dirs.is_none());
}

/// Bundle sizes with recorded media for a realistic ten-minute capture:
/// two cameras at 2 Mbit/s in one-minute segments (about 15 MB each) and
/// 90 s of voice chat in 30 bursts. Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn realistic_media_bundle_size() {
    let root = std::env::temp_dir().join(format!("gs-media-size-{}", rand::random::<u64>()));
    let t0 = 1_767_225_600_000i64;
    let put = |path: std::path::PathBuf, len: usize, modified: i64| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Incompressible, like encoded video.
        let bytes: Vec<u8> = (0..len)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3])
            .collect();
        std::fs::write(&path, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(modified as u64))
            .unwrap();
    };
    for camera in ["pad", "tower"] {
        for minute in 0..10i64 {
            let s = (t0 + minute * 60_000) / 1000 % 86_400;
            let name = format!(
                "2026-01-01_{:02}-{:02}-{:02}-000000.mp4",
                s / 3600,
                s / 60 % 60,
                s % 60
            );
            put(
                root.join("video").join(camera).join(name),
                15_000_000,
                t0 + (minute + 1) * 60_000,
            );
        }
    }
    for burst in 0..30i64 {
        let start = t0 + burst * 20_000;
        put(
            root.join("voice/crew")
                .join(format!("{start}-{}.wav", burst % 4)),
            44 + 3_000 * 32,
            start + 3_000,
        );
    }
    let dirs = crate::recording_bundle_media::MediaDirs {
        video: Some(root.join("video")),
        voice: Some(root.join("voice")),
    };
    for (video_mb, voice_mb) in [(None, None), (Some(64), Some(16))] {
        let request = crate::recording_bundle_media::Request {
            video: true,
            video_max_mb: video_mb,
            voice: true,
            voice_max_mb: voice_mb,
        };
        let started = std::time::Instant::now();
        let (files, summary) = crate::recording_bundle_media::entries(
            &request,
            &dirs,
            Some(t0),
            Some(t0 + 600_000),
            t0 + 86_400_000,
        )
        .await
        .unwrap();
        let mut zip = crate::flight_review::zip::Zip::new(0);
        for (path, bytes, _) in &files {
            zip.add_stored(path, bytes);
        }
        let bytes = zip.finish().len();
        println!(
            "realistic_media_bundle_size: caps {video_mb:?}/{voice_mb:?} MiB: video {} of {} clips, voice {} of {}, media entries {bytes} bytes, in {:?}",
            summary["video"]["included"],
            summary["video"]["candidates"],
            summary["voice"]["included"],
            summary["voice"]["candidates"],
            started.elapsed()
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn tiles_cover_the_coordinate() {
    assert_eq!(tile_of(0.0, 0.0, 1), (1, 1));
    assert_eq!(tile_of(31.758, -102.046, 14), (3547, 6666));
}

#[test]
fn the_near_grid_and_buildings_follow_the_heightmap_square() {
    let points = vec![
        json!({"latitude": 31.758, "longitude": -102.046}),
        json!({"latitude": 31.770, "longitude": -102.046}),
    ];
    let (route, extent) = terrain_route(&points).unwrap();
    assert_eq!(extent, 5_000.0);
    let (near, buildings) = terrain_extra_routes(&route, extent).unwrap();
    assert_eq!(
        near,
        "/api/terrain/heightmap?lat=31.758&lon=-102.046&extent_m=1250&size=129"
    );
    assert_eq!(
        buildings,
        "/api/buildings?lat=31.758&lon=-102.046&radius_m=2500&max_buildings=15000&encoding=gs26-bldg-v2"
    );
    // A 30 km square asks for buildings within the station's 8 km limit.
    let (_, wide) = terrain_extra_routes(&route.replace("5000", "30000"), 30_000.0).unwrap();
    assert!(wide.contains("radius_m=8000&"));
    assert!(terrain_extra_routes("/api/terrain/heightmap", 2_000.0).is_none());
}
