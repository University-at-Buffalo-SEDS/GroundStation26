use super::*;
use crate::rrls::{Mesh, Role};
use ring::signature::Ed25519KeyPair;
use serde_json::json;

struct Station {
    id: &'static str,
    runtime: Runtime,
    calibration: loadcell::LoadcellCalibrationFile,
    mesh: Mesh,
    calibration_path: PathBuf,
}
fn station(id: &'static str, directory: &std::path::Path, mass: f32) -> Station {
    let calibration = loadcell::LoadcellCalibrationFile {
        full_mass_kg: Some(mass),
        ..Default::default()
    };
    let calibration_path = directory.join(format!("{id}-calibration.json"));
    loadcell::save_at(&calibration, &calibration_path).unwrap();
    let peer = if id == "gs" { "rrls" } else { "gs" };
    let runtime = Runtime::new(
        "launch".into(),
        id.into(),
        vec![peer.into()],
        loadcell::mission::snapshot(&calibration).unwrap(),
        id == "gs",
        directory.join(format!("{id}-history.json")),
    )
    .unwrap();
    Station {
        id,
        runtime,
        calibration,
        calibration_path,
        mesh: Mesh::new(
            if id == "gs" {
                Role::Primary
            } else {
                Role::Rrls
            },
            if id == "gs" { 7 } else { 8 },
        ),
    }
}
fn directory(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mission-runtime-{name}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).unwrap();
    dir
}
fn exchange(stations: &mut [Station; 2], key: &Ed25519KeyPair, base: u64) {
    let mut delayed = Vec::new();
    let mut sent = 0;
    let mut attempts = 0;
    for tick in 0..3000 {
        let now = base + tick * 100;
        // The main station's direct rocket path stays healthy; settings
        // synchronization must also work while RRLS is a standby observer.
        let _ = stations[0]
            .mesh
            .incoming(true, &[b'R', b'S', 1, 0, 0, 0, 0, 0, 0], now);
        for (direction, station) in stations.iter_mut().enumerate() {
            station
                .runtime
                .observe(&Catalog::calibration_only(&station.calibration))
                .unwrap();
            station.mesh.tick(now);
            let runtime = &mut station.runtime;
            runtime
                .radio
                .poll(runtime.coordinator.store(), now, key, |_, wire| {
                    attempts += 1;
                    if attempts % 17 == 0 {
                        return false;
                    }
                    station.mesh.queue_settings(wire, now)
                })
                .unwrap();
            for _ in 0..4 {
                let Some(frame) = station.mesh.pop(now) else {
                    break;
                };
                sent += 1;
                if sent % 13 != 0 {
                    delayed.push((1 - direction, frame.command, frame.bytes));
                }
            }
        }
        if tick % 3 == 0 {
            for (to, command, wire) in delayed.drain(..).rev() {
                stations[to].mesh.incoming(command, &wire, now);
                if tick % 7 == 0 {
                    stations[to].mesh.incoming(command, &wire, now);
                }
            }
        }
        for station in &mut *stations {
            while let Some(wire) = station.mesh.take_settings() {
                station
                    .runtime
                    .receive(
                        &Catalog::calibration_only(&station.calibration),
                        &wire,
                        now,
                        key.public_key().as_ref(),
                    )
                    .unwrap();
                station.mesh.authenticated_settings_peer(now);
            }
            for pending in station.runtime.coordinator.pending() {
                loadcell::mission::apply_and_save(&mut station.calibration, &pending, |cfg| {
                    loadcell::save_at(cfg, &station.calibration_path)
                })
                .unwrap();
                station.runtime.coordinator.applied(&pending).unwrap();
                station.runtime.dirty = true;
                station.runtime.checkpoint().unwrap();
            }
        }
    }
    assert!(attempts > 17 && sent > 13);
    assert_eq!(
        stations[0].runtime.coordinator.store(),
        stations[1].runtime.coordinator.store()
    );
    assert!(!stations[0].mesh.active(base + 299_900));
    assert!(!stations[1].mesh.active(base + 299_900));
}
#[test]
fn real_mesh_calibration_sync_retains_offline_conflicts_restart_and_explicit_resolution() {
    let dir = directory("paired");
    let key = Ed25519KeyPair::from_seed_unchecked(&[47; 32]).unwrap();
    let mut stations = [station("gs", &dir, 17.0), station("rrls", &dir, 10.0)];
    exchange(&mut stations, &key, 0);
    assert_eq!(stations[1].calibration.full_mass_kg, Some(17.0));
    for (station, mass) in stations.iter_mut().zip([20.0, 21.0]) {
        station.calibration.full_mass_kg = Some(mass);
        loadcell::save_at(&station.calibration, &station.calibration_path).unwrap();
        station
            .runtime
            .observe(&Catalog::calibration_only(&station.calibration))
            .unwrap();
    }
    exchange(&mut stations, &key, 400_000);
    let reviewed = stations[0]
        .runtime
        .coordinator
        .store()
        .document("calibration/full_mass_kg")
        .unwrap()
        .clone();
    assert_eq!(reviewed.heads.len(), 2);
    assert_eq!(stations[0].calibration.full_mass_kg, Some(20.0));
    assert_eq!(stations[1].calibration.full_mass_kg, Some(21.0));
    let rrls = &mut stations[1];
    assert_eq!(rrls.id, "rrls");
    rrls.calibration =
        serde_json::from_slice(&std::fs::read(&rrls.calibration_path).unwrap()).unwrap();
    rrls.runtime = Runtime::new(
        "launch".into(),
        "rrls".into(),
        vec!["gs".into()],
        loadcell::mission::snapshot(&rrls.calibration).unwrap(),
        false,
        dir.join("rrls-history.json"),
    )
    .unwrap();
    assert_eq!(
        rrls.runtime
            .coordinator
            .store()
            .document("calibration/full_mass_kg")
            .unwrap()
            .heads
            .len(),
        2
    );
    {
        let primary = &mut stations[0];
        let history_before = primary.runtime.coordinator.store().clone();
        let original_path = primary.runtime.path.clone();
        let blocked = dir.join("not-a-directory");
        std::fs::write(&blocked, b"block").unwrap();
        primary.runtime.path = blocked.join("history.json");
        assert!(
            primary
                .runtime
                .resolve(
                    &Catalog::calibration_only(&primary.calibration),
                    Resolve {
                        key: "calibration/full_mass_kg".into(),
                        expected: reviewed.clone(),
                        value: json!(21.0),
                    }
                )
                .is_err()
        );
        assert_eq!(primary.runtime.coordinator.store(), &history_before);
        primary.runtime.path = original_path;
    }
    let primary = &mut stations[0];
    primary
        .runtime
        .resolve(
            &Catalog::calibration_only(&primary.calibration),
            Resolve {
                key: "calibration/full_mass_kg".into(),
                expected: reviewed.clone(),
                value: json!(21.0),
            },
        )
        .unwrap();
    let before = std::fs::read(&primary.runtime.path).unwrap();
    assert!(
        primary
            .runtime
            .resolve(
                &Catalog::calibration_only(&primary.calibration),
                Resolve {
                    key: "calibration/full_mass_kg".into(),
                    expected: reviewed,
                    value: json!(20.0),
                }
            )
            .is_err()
    );
    assert_eq!(std::fs::read(&primary.runtime.path).unwrap(), before);
    exchange(&mut stations, &key, 800_000);
    assert_eq!(stations[0].calibration.full_mass_kg, Some(21.0));
    assert_eq!(stations[1].calibration.full_mass_kg, Some(21.0));
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn invalid_typed_document_is_rejected_without_checkpoint_or_live_mutation() {
    let dir = directory("invalid");
    let mut station = station("gs", &dir, 17.0);
    station.runtime.checkpoint().unwrap();
    let before = std::fs::read(&station.runtime.path).unwrap();
    let doc = Document {
        heads: vec![paired_settings::Revision {
            clock: BTreeMap::from([("rrls".into(), 1)]),
            value: json!({"not_a_mass":true}),
        }],
    };
    assert!(
        Runtime::validate(
            &Catalog::calibration_only(&station.calibration),
            "calibration/full_mass_kg",
            &doc
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&station.runtime.path).unwrap(), before);
    assert_eq!(station.calibration.full_mass_kg, Some(17.0));
    std::fs::remove_dir_all(dir).unwrap();
}
/// Explicitly isolated process: fake config paths supplied by qualification runner.
#[tokio::test]
#[ignore = "requires isolated fake settings directory; never use operator configuration"]
async fn inert_worker_persists_saved_settings_without_outputs_or_qualification_changes() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let dir = PathBuf::from(
        std::env::var("GS_MISSION_ADAPTER_TEST_DIR")
            .expect("isolated fake settings directory required"),
    );
    for path in [
        crate::fill_targets::config_path(),
        crate::flight_setup::config_path(),
    ] {
        assert!(
            path.starts_with(&dir),
            "test must not access operator settings"
        );
    }
    for name in [
        "GS_GSE_CONFIG",
        "GS_AUTO_ZERO_CONFIG",
        "GS_LOADCELL_CALIBRATION_PATH",
        "GS_CALIBRATION_CONFIG_PATH",
        "GS_STATION_POSITIONS_PATH",
    ] {
        assert!(
            PathBuf::from(std::env::var(name).expect("explicit fake path required"))
                .starts_with(&dir),
            "test must not read or write operator configuration"
        );
    }
    let mut state = Arc::try_unwrap(crate::state::tests::test_app_state().await)
        .ok()
        .unwrap();
    let (commands, mut received) = tokio::sync::mpsc::channel(8);
    state.cmd_tx = commands;
    let state = Arc::new(state);
    state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .dry_self_test_confirmed = true;
    let before = serde_json::to_value(&state.gse.lock().unwrap().engine.status).unwrap();
    let current = Catalog::capture(&state).unwrap();
    let mut runtime = Runtime::new(
        "fake".into(),
        "gs".into(),
        vec!["rrls".into()],
        current.snapshot().unwrap(),
        true,
        dir.join("history.json"),
    )
    .unwrap();
    let mut desired = current.settings.as_ref().unwrap().clone();
    desired.fill.nitrous.target_mass_kg = 19.5;
    desired.flight.selected_profile_id = "wind_2".into();
    desired.limits.pressure_step_psi = 25.;
    desired.auto_zero.enabled = false;
    desired.positions.rrls = Some(crate::antenna::positions::Coordinate {
        latitude: 43.0,
        longitude: -78.8,
        altitude_m: None,
        accuracy_m: None,
        source: crate::antenna::positions::Source::Manual,
    });
    for (key, value) in desired.snapshot().unwrap() {
        let doc = Document {
            heads: vec![paired_settings::Revision {
                clock: BTreeMap::from([("gs".into(), 1), ("rrls".into(), 1)]),
                value,
            }],
        };
        Runtime::validate(&current, &key, &doc).unwrap();
        runtime
            .coordinator
            .merge("fake", &key, &doc, &runtime.actors)
            .unwrap();
        runtime.dirty = true;
    }
    let mesh = Arc::new(Mutex::new(Mesh::new(Role::Primary, 7)));
    let key = Ed25519KeyPair::from_seed_unchecked(&[88; 32]).unwrap();
    step(&mut runtime, &state, &mesh, &key).unwrap();
    assert!(
        matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "no Apply, valve, QD, abort or other output command may be sent"
    );
    assert!(runtime.coordinator.pending().is_empty());
    let unchanged = runtime.coordinator.store().clone();
    let tick_start = Instant::now();
    for _ in 0..100 {
        step(&mut runtime, &state, &mesh, &key).unwrap();
    }
    assert_eq!(
        runtime.coordinator.store(),
        &unchanged,
        "unchanged ticks must not invent local revisions"
    );
    eprintln!(
        "warm_inert_catalog: ticks=100 elapsed_us={}",
        tick_start.elapsed().as_micros()
    );
    assert!(matches!(
        received.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        state.fill_targets.lock().unwrap().nitrous.target_mass_kg,
        19.5
    );
    assert_eq!(
        crate::flight_setup::snapshot_saved()
            .unwrap()
            .selected_profile_id,
        "wind_2"
    );
    assert!(!state.auto_zero.lock().unwrap().settings().enabled);
    assert_eq!(
        crate::antenna::positions::saved_snapshot().unwrap(),
        desired.positions
    );
    let gse = state.gse.lock().unwrap();
    assert!(gse.engine.config.dry_self_test_confirmed);
    assert!(gse.calibration_import_allowed());
    assert_eq!(serde_json::to_value(&gse.engine.status).unwrap(), before);
}
#[tokio::test]
async fn hitl_start_remains_disabled_before_any_pairing_or_settings_worker() {
    crate::mode_suite!(Hitl);
    let state = crate::state::tests::test_app_state().await;
    assert!(start(state).is_none());
}
