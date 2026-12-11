use super::*;
use serde_json::json;

#[tokio::test]
async fn decided_chunks_go_back_on_the_stack_or_out_of_the_run() {
    use crate::failures::After;
    let progress = crate::progress::Progress::start_with(
        crate::progress::Phase {
            name: "buildings",
            unit: "chunks",
            levels: vec![crate::progress::Level {
                label: "z12".into(),
                planned: 9,
                pending: 9,
            }],
            disk: None,
            reserve: 0,
        },
        false,
        None,
    );
    let decided = |after: After| tokio::spawn(async move { after });
    let mut stack = vec![(12, 9, 9)];
    let mut rounds = std::collections::HashMap::new();
    let mut waiting = vec![
        ((12, 1, 1), decided(After::Retry)),
        ((12, 2, 2), decided(After::Requeue)),
        ((12, 3, 3), decided(After::Skip)),
    ];
    // Blocking waits for the oldest; the others are applied once decided.
    settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
        .await
        .unwrap();
    tokio::task::yield_now().await;
    settle(&mut waiting, &mut stack, &mut rounds, &progress, false)
        .await
        .unwrap();
    assert!(waiting.is_empty());
    // Retry: next to pop; later: popped last; skipped: counted as failed.
    assert_eq!(stack, vec![(12, 2, 2), (12, 9, 9), (12, 1, 1)]);
    assert_eq!(rounds[&(12, 1, 1)], 2);
    assert_eq!(progress.snapshot().failed, 1);
    let mut waiting = vec![((12, 4, 4), decided(After::Fail))];
    assert!(
        settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("12/4/4")
    );
    let mut waiting = vec![((12, 5, 5), decided(After::Quit))];
    assert!(
        settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
            .await
            .unwrap_err()
            .is::<crate::progress::Stopped>()
    );
    progress.finish().await;
}

fn tags(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

#[test]
fn lengths_parse_metres_feet_and_decimal_commas() {
    assert_eq!(parse_length_m("12"), Some(12.0));
    assert_eq!(parse_length_m("12.5 m"), Some(12.5));
    assert_eq!(parse_length_m("12,5"), Some(12.5));
    assert_eq!(parse_length_m("7m"), Some(7.0));
    assert!((parse_length_m("40 ft").unwrap() - 12.192).abs() < 1e-3);
    assert!((parse_length_m("12'6\"").unwrap() - 3.81).abs() < 1e-3);
    assert_eq!(parse_length_m("10;12"), Some(10.0));
    assert_eq!(parse_length_m("tall"), None);
    assert_eq!(parse_length_m("-3"), None);
}

#[test]
fn heights_follow_height_levels_parts_and_defaults() {
    assert_eq!(
        heights(&tags(json!({"building": "yes", "height": "24"}))),
        (24.0, 0.0)
    );
    assert_eq!(
        heights(&tags(json!({"building": "yes", "building:levels": "4"}))),
        (12.0, 0.0)
    );
    assert_eq!(
        heights(&tags(
            json!({"building": "house", "building:levels": "2", "roof:levels": "1"})
        )),
        (9.0, 0.0)
    );
    // Parts: min_height, else building:min_level x 3 m.
    assert_eq!(
        heights(&tags(
            json!({"building:part": "yes", "height": "30", "min_height": "10"})
        )),
        (30.0, 10.0)
    );
    assert_eq!(
        heights(&tags(
            json!({"building:part": "yes", "building:levels": "8", "building:min_level": "5"})
        )),
        (24.0, 15.0)
    );
    // Defaults: small outbuildings 3 m, others 6 m, a raised part 3 m above its base.
    assert_eq!(
        heights(&tags(json!({"building": "garage"}))),
        (SMALL_HEIGHT_M, 0.0)
    );
    assert_eq!(
        heights(&tags(json!({"building": "yes"}))),
        (DEFAULT_HEIGHT_M, 0.0)
    );
    assert_eq!(
        heights(&tags(json!({"building:part": "yes", "min_height": "20"}))),
        (23.0, 20.0)
    );
    // The top always clears the base; absurd values are capped.
    assert_eq!(
        heights(&tags(
            json!({"building": "yes", "height": "5", "min_height": "8"})
        )),
        (8.5, 8.0)
    );
    assert_eq!(
        heights(&tags(json!({"building": "yes", "height": "5000"}))).0,
        MAX_HEIGHT_M
    );
}

fn square(lon: f64, lat: f64, d: f64) -> Value {
    json!([{"lat": lat, "lon": lon}, {"lat": lat, "lon": lon + d}, {"lat": lat + d, "lon": lon + d}, {"lat": lat + d, "lon": lon}, {"lat": lat, "lon": lon}])
}

#[test]
fn overpass_reply_parses_ways_relations_and_drops_outlines_with_parts() {
    let reply = json!({"elements": [
        {"type": "way", "id": 1, "tags": {"building": "yes", "building:levels": "3"}, "geometry": square(-78.79, 43.0, 0.0002)},
        // An outline (2) with a part (3) inside: the outline is dropped.
        {"type": "way", "id": 2, "tags": {"building": "yes", "height": "40"}, "geometry": square(-78.78, 43.0, 0.0004)},
        {"type": "way", "id": 3, "tags": {"building:part": "yes", "height": "40", "min_height": "12"}, "geometry": square(-78.7799, 43.0001, 0.0001)},
        // A multipolygon whose outer ring is split over two member ways.
        {"type": "relation", "id": 4, "tags": {"type": "multipolygon", "building": "school"}, "members": [
            {"type": "way", "role": "outer", "geometry": [{"lat": 43.01, "lon": -78.80}, {"lat": 43.01, "lon": -78.799}, {"lat": 43.011, "lon": -78.799}]},
            {"type": "way", "role": "outer", "geometry": [{"lat": 43.01, "lon": -78.80}, {"lat": 43.011, "lon": -78.80}, {"lat": 43.011, "lon": -78.799}]},
            {"type": "way", "role": "inner", "geometry": square(-78.7996, 43.0104, 0.0001)}
        ]},
        {"type": "way", "id": 5, "tags": {"building": "no"}, "geometry": square(-78.77, 43.0, 0.0002)},
        {"type": "way", "id": 6, "tags": {"amenity": "parking"}, "geometry": square(-78.76, 43.0, 0.0002)},
        // Degenerate: too small after simplification.
        {"type": "way", "id": 7, "tags": {"building": "yes"}, "geometry": square(-78.75, 43.0, 0.000001)}
    ]});
    let list = parse_overpass(reply.to_string().as_bytes()).unwrap();
    assert_eq!(list.len(), 3, "{list:?}");
    assert_eq!((list[0].height_m, list[0].ring.len()), (9.0, 4));
    assert!(list[1].part && list[1].min_height_m == 12.0);
    assert_eq!(
        (list[2].height_m, list[2].ring.len()),
        (DEFAULT_HEIGHT_M, 4)
    );
    let timeout = json!({"elements": [], "remark": "runtime error: Query timed out in \"query\" at line 1 after 181 seconds."});
    assert!(
        parse_overpass(timeout.to_string().as_bytes())
            .unwrap_err()
            .is::<SplitNeeded>()
    );
    assert!(parse_overpass(b"<html>busy</html>").is_err());
}

#[test]
fn simplification_removes_collinear_and_duplicate_points() {
    let ring = vec![
        (-78.79, 43.0),
        (-78.7895, 43.0),
        (-78.7895, 43.0),
        (-78.789, 43.0),
        (-78.789, 43.0005),
        (-78.79, 43.0005),
        (-78.79, 43.0),
    ];
    assert_eq!(simplify(&ring).unwrap().len(), 4);
    assert!(simplify(&[(-78.79, 43.0), (-78.789, 43.0)]).is_none());
}

#[test]
fn tiles_round_trip_compactly() {
    let (lon, lat) = (-78.7890, 43.0008);
    let (fx, fy) = tile_xy(lon, lat, TILE_ZOOM);
    let (x, y) = (fx as u32, fy as u32);
    let b = Footprint {
        ring: vec![
            (lon, lat),
            (lon + 0.0003, lat),
            (lon + 0.0003, lat + 0.0002),
            (lon, lat + 0.0002),
        ],
        height_m: 12.3,
        min_height_m: 1.5,
        part: false,
        look: Appearance::default(),
    };
    let raw = encode_tile(TILE_ZOOM, x, y, &[b.clone(), b.clone()]);
    assert!(raw.len() < 40, "{}", raw.len());
    let decoded = decode_tile(&raw).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!((decoded[0].height_m, decoded[0].min_height_m), (12.3, 1.5));
    let (qx, qy) = decoded[0].ring[0];
    assert!(((qx as f64) / EXTENT - (fx - f64::from(x))).abs() < 1.0 / EXTENT);
    assert!(((qy as f64) / EXTENT - (fy - f64::from(y))).abs() < 1.0 / EXTENT);
    // North of the first point: smaller y.
    assert!(decoded[0].ring[3].1 < qy);
    assert_eq!(decompress(&compress(&raw).unwrap()).unwrap(), raw);
    assert!(decode_tile(&raw[..raw.len() - 1]).is_err());
    assert!(decode_tile(b"PNG\x00\x01").is_err());
}

#[test]
fn regions_are_the_high_detail_boxes_only() {
    let gs = regions(Profile::GroundStation);
    assert!(!gs.contains(&crate::NA_BOUNDS));
    assert!(gs.contains(&crate::URRG_BOUNDS) && gs.contains(&crate::profile::UB_BOUNDS));
    assert_eq!(regions(Profile::Rrls), crate::profile::RRLS_BOUNDS);
    // A continental point far from every box gets no chunk.
    let all = chunks(gs);
    let (fx, fy) = tile_xy(-100.0, 45.0, CHUNK_ZOOM);
    assert!(!all.contains(&(CHUNK_ZOOM, fx as u32, fy as u32)));
    let rrls = chunks(regions(Profile::Rrls));
    assert!(rrls.len() < 60, "{}", rrls.len());
    // Every chunk is clipped to the boxes it touches.
    for &c in &rrls {
        let q = query_bounds(c, regions(Profile::Rrls)).unwrap();
        assert!(
            regions(Profile::Rrls)
                .iter()
                .any(|r| intersect(q, *r).is_some())
        );
        let cell = tile_bounds(c.0, c.1, c.2);
        assert!(
            q.0 >= cell.0 - 1e-9
                && q.2 <= cell.2 + 1e-9
                && q.1 >= cell.1 - 1e-9
                && q.3 <= cell.3 + 1e-9
        );
    }
}

#[test]
fn chunking_assigns_each_building_once_and_tracks_splits() {
    let regions = [crate::URRG_BOUNDS];
    let chunk = chunks(&regions)[0];
    let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
    let inside = Footprint {
        ring: vec![
            (cell.0 + 0.001, cell.3 - 0.001),
            (cell.0 + 0.0012, cell.3 - 0.001),
            (cell.0 + 0.0012, cell.3 - 0.0012),
        ],
        height_m: 6.0,
        min_height_m: 0.0,
        part: false,
        look: Appearance::default(),
    };
    let mut outside = inside.clone();
    for p in &mut outside.ring {
        p.0 -= 0.01;
    }
    let tiles = tiles_for_chunk(chunk, &[cell], vec![inside.clone(), outside]);
    assert_eq!(tiles.values().map(Vec::len).sum::<usize>(), 1);
    // A building outside every region is dropped even inside the chunk.
    assert!(tiles_for_chunk(chunk, &[(0.0, 0.0, 1.0, 1.0)], vec![inside]).is_empty());
    let mut done = HashSet::new();
    assert!(!chunk_done(&done, (12, 10, 10)));
    for i in 0..4 {
        done.insert((13, 20 + (i & 1), 20 + (i >> 1)));
    }
    assert!(chunk_done(&done, (12, 10, 10)));
    assert!(!chunk_done(&done, (12, 11, 10)));
    assert!(
        overpass_query((-77.3, 42.6, -77.05, 42.8))
            .contains("(42.6000000,-77.3000000,42.8000000,-77.0500000)")
    );
    assert_eq!(form_encode("a b=\"c\""), "a%20b%3D%22c%22");
}

fn scratch(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "gs-buildings-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[tokio::test]
async fn saved_chunks_resume_and_count_toward_the_rrls_budget() {
    let root = scratch("save");
    let path = root.join(BUNDLE_FILE);
    let budget = DatasetBudget::open_with_database_cap(&path, MAX_DATABASE_BYTES).unwrap();
    let pool = init_bundle(&path, Some(budget.clone())).await.unwrap();
    let regions = [crate::URRG_BOUNDS];
    let chunk = chunks(&regions)[0];
    let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
    let (lon, lat) = ((cell.0 + cell.2) / 2.0, (cell.1 + cell.3) / 2.0);
    let b = Footprint {
        ring: vec![
            (lon, lat),
            (lon + 0.0003, lat),
            (lon + 0.0003, lat + 0.0002),
        ],
        height_m: 9.0,
        min_height_m: 0.0,
        part: false,
        look: Appearance::default(),
    };
    let tiles = tiles_for_chunk(chunk, &[cell], vec![b]);
    assert_eq!(
        save_chunk(
            &pool,
            Some(&budget),
            &root,
            chunk,
            &chunk_query(chunk, &regions),
            &tiles
        )
        .await
        .unwrap(),
        1
    );
    let done = done_chunks(&pool).await.unwrap();
    assert!(chunk_done(&done, chunk));
    let blob: Vec<u8> = sqlx::query_scalar("SELECT data FROM building_tiles")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(decode_tile(&decompress(&blob).unwrap()).unwrap().len(), 1);
    let attribution: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key = 'attribution'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(attribution.contains("OpenStreetMap"));
    pool.close().await;
    drop(budget);
    // A full dataset refuses the buildings writer before it starts.
    let tight = DatasetBudget::open_limits(&path, 1024 * 1024 * 1024, MAX_DATABASE_BYTES);
    assert!(tight.is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

fn building_at(lon: f64, lat: f64) -> Footprint {
    Footprint {
        ring: vec![
            (lon, lat),
            (lon + 0.0003, lat),
            (lon + 0.0003, lat + 0.0002),
        ],
        height_m: 9.0,
        min_height_m: 0.0,
        part: false,
        look: Appearance::default(),
    }
}

async fn tile_rows(pool: &SqlitePool) -> Vec<(i64, i64, i64)> {
    sqlx::query_as("SELECT x, y, count FROM building_tiles ORDER BY x, y")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_newer_fetch_replaces_the_chunk_wholesale_and_its_split_records() {
    let root = scratch("replace");
    let path = root.join(BUNDLE_FILE);
    let pool = init_bundle(&path, None).await.unwrap();
    let regions = [crate::URRG_BOUNDS];
    let chunk = chunks(&regions)[0];
    let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
    let q = chunk_query(chunk, &regions);
    // An older fetch: two buildings in two different z15 tiles.
    let a = building_at(cell.0 + 0.001, cell.3 - 0.001);
    let b = building_at(cell.2 - 0.002, cell.1 + 0.002);
    save_chunk(
        &pool,
        None,
        &root,
        chunk,
        &q,
        &tiles_for_chunk(chunk, &[cell], vec![a.clone(), b]),
    )
    .await
    .unwrap();
    assert_eq!(tile_rows(&pool).await.len(), 2);
    // A split record from a still older run inside the same chunk.
    sqlx::query("INSERT INTO building_chunks (z, x, y, buildings, fetched_at, query) VALUES (?, ?, ?, 0, 1, NULL)")
        .bind(i64::from(chunk.0 + 1))
        .bind(i64::from(chunk.1 * 2))
        .bind(i64::from(chunk.2 * 2))
        .execute(&pool)
        .await
        .unwrap();
    // The newer fetch has only building `a`: `b`'s tile must go, not linger.
    save_chunk(
        &pool,
        None,
        &root,
        chunk,
        &q,
        &tiles_for_chunk(chunk, &[cell], vec![a]),
    )
    .await
    .unwrap();
    let rows = tile_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, 1);
    assert_eq!(done_chunks(&pool).await.unwrap(), HashSet::from([chunk]));
    // Saving a split child replaces its parent's record and only its own tiles.
    let child = (chunk.0 + 1, chunk.1 * 2 + 1, chunk.2 * 2 + 1);
    save_chunk(
        &pool,
        None,
        &root,
        child,
        &chunk_query(child, &regions),
        &BTreeMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(done_chunks(&pool).await.unwrap(), HashSet::from([child]));
    assert_eq!(
        tile_rows(&pool).await.len(),
        1,
        "the parent's other tiles stay until their own chunk is refetched"
    );
    pool.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn chunks_from_older_fetches_or_other_clipping_are_stale() {
    let root = scratch("stale");
    let path = root.join(BUNDLE_FILE);
    let pool = init_bundle(&path, None).await.unwrap();
    let regions = [
        crate::profile::MIDLAND_BOUNDS,
        crate::profile::MIDLAND_LAUNCH_BOUNDS,
    ];
    let all = chunks(&regions);
    let (current, legacy, clipped, old) = (all[0], all[1], all[2], all[3]);
    for (c, at, q) in [
        (current, 500, Some(chunk_query(current, &regions))),
        (legacy, 500, None),
        // Saved when only the city box existed: clipped differently.
        (
            clipped,
            500,
            Some(chunk_query(clipped, &[crate::profile::MIDLAND_BOUNDS])),
        ),
        (old, 50, Some(chunk_query(old, &regions))),
    ] {
        sqlx::query("INSERT INTO building_chunks (z, x, y, buildings, fetched_at, query) VALUES (?, ?, ?, 0, ?, ?)")
            .bind(i64::from(c.0))
            .bind(i64::from(c.1))
            .bind(i64::from(c.2))
            .bind(at)
            .bind(q)
            .execute(&pool)
            .await
            .unwrap();
    }
    let differs =
        chunk_query(clipped, &regions) != chunk_query(clipped, &[crate::profile::MIDLAND_BOUNDS]);
    let fresh = fresh_chunks(&pool, &regions, 0).await.unwrap();
    assert!(fresh.contains(&current) && fresh.contains(&old));
    assert!(!fresh.contains(&legacy));
    assert_eq!(fresh.contains(&clipped), !differs);
    // --refresh-older-than: the chunk fetched at 50 is due.
    let fresh = fresh_chunks(&pool, &regions, 100).await.unwrap();
    assert!(fresh.contains(&current) && !fresh.contains(&old));
    pool.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn pruning_drops_buildings_outside_the_kept_regions_only() {
    let root = scratch("prune");
    let path = root.join(BUNDLE_FILE);
    let pool = init_bundle(&path, None).await.unwrap();
    // One chunk in URRG, one in the old Buffalo-Rochester corridor (Batavia).
    let batavia = (-78.30, 42.95, -78.10, 43.05);
    for region in [crate::URRG_BOUNDS, batavia] {
        let chunk = chunks(&[region])[0];
        let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
        let r = intersect(cell, region).unwrap();
        let f = building_at((r.0 + r.2) / 2.0, (r.1 + r.3) / 2.0);
        save_chunk(
            &pool,
            None,
            &root,
            chunk,
            &chunk_query(chunk, &[region]),
            &tiles_for_chunk(chunk, &[region], vec![f]),
        )
        .await
        .unwrap();
    }
    assert_eq!(tile_rows(&pool).await.len(), 2);
    let keep = [crate::URRG_BOUNDS, crate::profile::UB_BOUNDS];
    let (tiles, chunk_rows, _) = select_outside(&pool, &keep).await.unwrap();
    assert_eq!((tiles.len(), chunk_rows.len()), (1, 1));
    prune(&pool, None, &root, Some(&keep)).await.unwrap();
    assert_eq!(tile_rows(&pool).await.len(), 1);
    assert_eq!(
        done_chunks(&pool).await.unwrap(),
        HashSet::from([chunks(&[crate::URRG_BOUNDS])[0]])
    );
    // Off keeps everything.
    prune(&pool, None, &root, None).await.unwrap();
    prune(&pool, None, &root, Some(&[])).await.unwrap();
    assert!(tile_rows(&pool).await.is_empty());
    pool.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}
