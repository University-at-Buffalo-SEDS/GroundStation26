use super::*;
use serde_json::json;

fn tags(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

#[test]
fn appearance_tags_become_codes() {
    let a = appearance(&tags(json!({
        "building": "apartments", "building:levels": "4.4", "roof:levels": "1",
        "building:material": "Brick", "roof:material": "roof_tiles", "roof:shape": "half-hipped",
        "building:colour": "#c9a", "roof:colour": "dark grey"
    })));
    assert_eq!(a.kind, code(KINDS, Some("residential")));
    assert_eq!((a.levels, a.roof_levels), (4, 1));
    assert_eq!(a.wall_material, 1);
    assert_eq!(a.roof_material, 1);
    assert_eq!(a.roof_shape, code(ROOF_SHAPES, Some("half-hipped")));
    assert_eq!(a.roof_shape, 9);
    assert_eq!(a.wall_colour, Some([0xcc, 0x99, 0xaa]));
    assert_eq!(a.roof_colour, Some([169, 169, 169]));
    // Untagged and unknown values are empty.
    assert!(appearance(&tags(json!({"building": "yes"}))).is_empty());
    let odd = appearance(&tags(
        json!({"building": "spaceship", "building:material": "cheese", "roof:colour": "bad"}),
    ));
    assert!(odd.is_empty(), "{odd:?}");
    // A part names its kind with building:part.
    assert_eq!(
        appearance(&tags(json!({"building:part": "church"}))).kind,
        code(KINDS, Some("church"))
    );
    assert_eq!(parse_colour("#FF8000"), Some([255, 128, 0]));
    assert_eq!(parse_colour("ff8000"), Some([255, 128, 0]));
    assert_eq!(parse_colour("Light_Grey"), Some([211, 211, 211]));
    assert_eq!(parse_colour("#12"), None);
    assert_eq!(code(WALL_MATERIALS, Some("vinyl")), 5);
    assert_eq!(code(ROOF_MATERIALS, Some("asphalt_shingle")), 4);
}

#[test]
fn records_round_trip_compactly() {
    let full = Appearance {
        kind: 3,
        levels: 12,
        roof_levels: 2,
        wall_material: 3,
        roof_material: 2,
        roof_shape: 1,
        wall_colour: Some([1, 2, 3]),
        roof_colour: Some([4, 5, 6]),
    };
    let house = Appearance {
        kind: 1,
        ..Appearance::default()
    };
    let mut out = Vec::new();
    for a in [full, house, Appearance::default()] {
        a.encode(&mut out);
    }
    // 1 + 6 + 3 + 3, then 2, then 1.
    assert_eq!(out.len(), 13 + 2 + 1);
    let mut at = 0;
    assert_eq!(Appearance::decode(&out, &mut at).unwrap(), full);
    assert_eq!(Appearance::decode(&out, &mut at).unwrap(), house);
    assert!(Appearance::decode(&out, &mut at).unwrap().is_empty());
    assert_eq!(at, out.len());
    assert!(Appearance::decode(&out[..5], &mut 0).is_err());

    let mut b = Footprint {
        ring: vec![(0.0, 0.0), (0.001, 0.0), (0.0, 0.001)],
        height_m: 6.0,
        min_height_m: 0.0,
        part: false,
        look: Appearance::default(),
    };
    assert!(encode_looks(&[b.clone(), b.clone()]).is_none());
    b.look = full;
    let raw = encode_looks(&[
        Footprint {
            look: house,
            ..b.clone()
        },
        b,
    ])
    .unwrap();
    assert_eq!(&raw[..4], LOOK_MAGIC);
    assert_eq!(decode_looks(&raw).unwrap(), vec![house, full]);
    assert!(decode_looks(&raw[..raw.len() - 1]).is_err());
    assert!(decode_looks(b"GSB1\x00").is_err());
}

fn scratch(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "gs-buildings-look-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn building(lon: f64, lat: f64, look: Appearance) -> Footprint {
    Footprint {
        ring: vec![
            (lon, lat),
            (lon + 0.0003, lat),
            (lon + 0.0003, lat + 0.0002),
        ],
        height_m: 9.0,
        min_height_m: 0.0,
        part: false,
        look,
    }
}

async fn look_rows(pool: &SqlitePool) -> Vec<(i64, i64, i64, Vec<u8>)> {
    sqlx::query_as("SELECT x, y, tile_crc, data FROM building_appearance ORDER BY x, y")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn appearance_rows_are_written_replaced_and_pruned_with_their_tiles() {
    let root = scratch("rows");
    let path = root.join(BUNDLE_FILE);
    let pool = init_bundle(&path, None).await.unwrap();
    let region = crate::URRG_BOUNDS;
    let chunk = chunks(&[region])[0];
    let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
    let r = intersect(cell, region).unwrap();
    let (lon, lat) = ((r.0 + r.2) / 2.0, (r.1 + r.3) / 2.0);
    let brick = Appearance {
        kind: 1,
        wall_material: 1,
        ..Appearance::default()
    };
    let list = vec![
        building(lon, lat, brick),
        building(lon + 0.001, lat, Appearance::default()),
    ];
    let q = chunk_query(chunk, &[region]);
    save_chunk(
        &pool,
        None,
        &root,
        chunk,
        &q,
        &tiles_for_chunk(chunk, &[region], list),
    )
    .await
    .unwrap();
    let rows = look_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    let (tile, count): (Vec<u8>, i64) =
        sqlx::query_as("SELECT data, count FROM building_tiles WHERE x = ? AND y = ?")
            .bind(rows[0].0)
            .bind(rows[0].1)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows[0].2, i64::from(tile_crc(&tile)));
    let looks = decode_looks(&decompress(&rows[0].3).unwrap()).unwrap();
    assert_eq!(looks.len() as i64, count);
    assert!(looks.contains(&brick));
    // A refetch without appearance tags drops the chunk's old records with its tiles.
    let plain = vec![building(lon, lat, Appearance::default())];
    save_chunk(
        &pool,
        None,
        &root,
        chunk,
        &q,
        &tiles_for_chunk(chunk, &[region], plain),
    )
    .await
    .unwrap();
    assert!(look_rows(&pool).await.is_empty());
    // Pruning removes a tile's record with the tile.
    let list = vec![building(lon, lat, brick)];
    save_chunk(
        &pool,
        None,
        &root,
        chunk,
        &q,
        &tiles_for_chunk(chunk, &[region], list),
    )
    .await
    .unwrap();
    assert_eq!(look_rows(&pool).await.len(), 1);
    prune(&pool, None, &root, Some(&[crate::profile::UB_BOUNDS]))
        .await
        .unwrap();
    assert!(look_rows(&pool).await.is_empty());
    pool.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}

/// A bundle saved before appearance existed (no `building_appearance` table)
/// stays complete: opening it adds the empty table, keeps every tile and
/// never marks a chunk for refetching.
#[tokio::test]
async fn bundles_saved_before_appearance_stay_current() {
    let root = scratch("legacy");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join(BUNDLE_FILE);
    let region = crate::URRG_BOUNDS;
    let chunk = chunks(&[region])[0];
    {
        let pool = crate::open_bundle_database_with_budget(&path, None)
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE building_tiles (z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, count INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY (z, x, y)) WITHOUT ROWID",
            "CREATE TABLE building_chunks (z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, buildings INTEGER NOT NULL, fetched_at INTEGER NOT NULL, query TEXT, PRIMARY KEY (z, x, y)) WITHOUT ROWID",
            "INSERT INTO building_tiles VALUES (15, 1, 2, 1, x'00')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        // The query string an older downloader recorded: the v1 encoding and the clipped bounds.
        let b = query_bounds(chunk, &[region]).unwrap();
        let old_query = format!("gs26-bldg-v1:{:.7},{:.7},{:.7},{:.7}", b.0, b.1, b.2, b.3);
        sqlx::query("INSERT INTO building_chunks VALUES (?, ?, ?, 1, 1000, ?)")
            .bind(i64::from(chunk.0))
            .bind(i64::from(chunk.1))
            .bind(i64::from(chunk.2))
            .bind(old_query)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
    let pool = init_bundle(&path, None).await.unwrap();
    assert!(look_rows(&pool).await.is_empty());
    let tiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM building_tiles")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tiles, 1);
    assert!(
        fresh_chunks(&pool, &[region], 0)
            .await
            .unwrap()
            .contains(&chunk)
    );
    pool.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}
