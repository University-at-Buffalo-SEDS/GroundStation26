/// Preparing a Launch is not a write: only the admitted packet is.
#[test]
fn a_prepared_launch_is_noted_on_the_wire_only_once_admitted() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "a_prepared_launch_is_noted_on_the_wire_only_once_admitted",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router =
        sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_793_563_200_000,
        ))
        .unwrap();
    let before = super::last_flight_state_wire_for_test();
    super::prepare_launch_state(&router).unwrap();
    assert_eq!(super::last_flight_state_wire_for_test(), before);
    super::note_admitted_launch();
    assert!(super::last_flight_state_wire_for_test() > before);
}

#[test]
fn the_latest_flight_state_is_resent_once_after_writes_settle() {
    use super::{FLIGHT_STATE_SETTLE, settle_resend_due};
    let quiet = Some(FLIGHT_STATE_SETTLE.as_millis() as u64);
    assert!(!settle_resend_due(None, Some(7), None), "no write yet");
    assert!(!settle_resend_due(quiet, None, None), "no own value");
    assert!(
        !settle_resend_due(quiet.map(|ms| ms / 2), Some(7), None),
        "still in the burst"
    );
    assert!(
        settle_resend_due(quiet, Some(7), None),
        "quiet: re-send the latest"
    );
    assert!(
        !settle_resend_due(quiet, Some(7), Some(7)),
        "already settled: once only"
    );
    assert!(
        settle_resend_due(quiet, Some(8), Some(7)),
        "a newer write settles again"
    );
}

/// The quiet period is network time. Under the full-bay simulator's router
/// divisor of eight, 3 s of wall time is only 375 ms of network time: a write
/// made that long ago is still in its burst, as it is for the router.
#[test]
fn the_settle_quiet_period_is_network_time() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "the_settle_quiet_period_is_network_time",
    ) {
        return;
    }
    // SAFETY: this case runs alone in its own process (isolated_native_case).
    unsafe { std::env::set_var("GS_SIM_ROUTER_TIME_DIVISOR", "8") };
    let wall = std::time::Instant::now();
    let three_wall_seconds_ago = crate::ValidationInstant {
        wall: wall
            .checked_sub(super::FLIGHT_STATE_SETTLE)
            .expect("monotonic clock older than the settle period")
            .into(),
        simulated_ms: None,
    };
    let quiet = super::quiet_ms(Some(three_wall_seconds_ago)).unwrap();
    assert!((375..1_000).contains(&quiet), "{quiet} ms");
    assert!(!super::settle_resend_due(Some(quiet), Some(7), None));
}

use super::*;
use sedsnet::router::{EndpointHandler, RouterConfig};
/// Bench 2026-11-11: after the failover the RRLS refused its own underglow
/// toggle with PermissionDenied, because its outputs stayed read-only.
#[test]
fn a_takeover_makes_the_rrls_outputs_writable_and_hand_back_restores_read_only() {
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(RouterConfig::new([]).with_sender("RRLS"));
    let output = NetworkOutput::Underglow;
    let ty = crate::telemetry_schema::data_type(output.data_type());
    router
        .enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    let write = |r: &Router| {
        r.set_network_variable(packet(output.data_type(), output.endpoint(), 1).unwrap())
    };
    assert!(matches!(
        write(&router),
        Err(sedsnet::TelemetryError::PermissionDenied)
    ));
    set_takeover_outputs_writable(&router, true).unwrap();
    assert!(write(&router).is_ok());
    set_takeover_outputs_writable(&router, false).unwrap();
    assert!(matches!(
        write(&router),
        Err(sedsnet::TelemetryError::PermissionDenied)
    ));
}

#[test]
fn qualification_requires_fresh_startup_zero_and_exact_restart_restoration() {
    let root = std::env::temp_dir().join(format!(
        "gs-qualified-boot-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let path = root.join("variables.json");
    assert!(verify_qualification_boot_cache(&path, 0, 0).is_ok());
    assert!(verify_qualification_boot_cache(&path, 0, 1).is_err());
    assert!(verify_qualification_boot_cache(&path, 4, 0).is_err());
    let mut first = VariableStore::new(path.clone());
    first
        .commit(PersistentVariables {
            flight_state: 1,
            ..PersistentVariables::default()
        })
        .unwrap();
    let restored = VariableStore::new(path.clone());
    assert!(verify_qualification_boot_cache(&path, 4, restored.values.flight_state).is_ok());
    assert!(verify_qualification_boot_cache(&path, 8, 1).is_ok());
    assert!(verify_qualification_boot_cache(&path, 4, 0).is_err());
    assert!(verify_qualification_boot_cache(&path, 0, 1).is_err());
    fs::write(&path, "invalid retained cache").unwrap();
    assert!(verify_qualification_boot_cache(&path, 4, 0).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn default_cache_is_owned_by_each_test_process_and_explicit_paths_are_preserved() {
    const CHILD: &str = "GS_NETWORK_CACHE_ISOLATION_TEST_CHILD";
    const NAME: &str = "network_variables::tests::default_cache_is_owned_by_each_test_process_and_explicit_paths_are_preserved";
    const MARKER: &str = "GS_NETWORK_CACHE_RESULT ";
    if let Ok(value) = std::env::var(CHILD) {
        let state = value.parse::<u8>().unwrap();
        let path = cache_path();
        // Fail before writing anything if the old shared production default is selected.
        assert_ne!(path, PathBuf::from(DEFAULT_CACHE_PATH));
        assert!(path.starts_with(std::env::temp_dir()));
        assert_eq!(
            cache_path(),
            path,
            "one process must retain one default store"
        );
        persist(
            &path,
            PersistentVariables {
                flight_state: state,
                ..Default::default()
            },
        )
        .unwrap();
        println!("{MARKER}{}", serde_json::json!({"path":path,"state":state}));
        return;
    }
    let root = crate::test_tmp::dir("network-cache-owner-proof");
    let explicit = root.join("explicit.json");
    let mut children = Vec::new();
    for state in [1u8, 2, 3] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, state.to_string())
            // The children's default caches go in `root` and stay after they
            // exit, to be read here; `root` goes when this test ends.
            .env("TMPDIR", &root)
            .env(crate::test_tmp::KEEP_ENV, "1");
        if state == 3 {
            child.env("GS_NETWORK_VARIABLE_CACHE", &explicit);
        } else {
            child.env_remove("GS_NETWORK_VARIABLE_CACHE");
        }
        children.push(
            child
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    let mut paths = Vec::new();
    let outputs = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect::<Vec<_>>();
    for (index, output) in outputs.into_iter().enumerate() {
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let row = stdout
            .lines()
            .find_map(|line| line.split_once(MARKER).map(|(_, row)| row))
            .expect("child cache ownership report");
        let row: serde_json::Value = serde_json::from_str(row).unwrap();
        let path = PathBuf::from(row["path"].as_str().unwrap());
        assert_eq!(
            load(&path).flight_state,
            index as u8 + 1,
            "another test process must not replace this process's cache"
        );
        paths.push(path);
    }
    assert_ne!(
        paths[0], paths[1],
        "forked tests must not share json or json.tmp paths"
    );
    assert_eq!(
        paths[2], explicit,
        "explicit restart-test/config paths remain unchanged"
    );
    for path in &paths[..2] {
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn daq_clock_ignores_uptime_and_overflow_but_preserves_valid_network_utc() {
    let wall = 1_800_000_000_000;
    for invalid in [None, Some(0), Some(500_000), Some(u64::MAX)] {
        assert_eq!(usable_daq_utc(invalid, wall), wall);
    }
    assert_eq!(usable_daq_utc(Some(wall as u64 + 1234), wall), wall + 1234);
    let router = Router::new(RouterConfig::new([]));
    crate::telemetry_task::refresh_host_network_time(&router, wall as u64);
    let utc = router.network_time().unwrap().unix_time_ms.unwrap();
    assert!((wall as u64..wall as u64 + 1000).contains(&utc));
}

#[test]
fn daq_deadline_uses_t_zero_not_launch_button_or_reconnect_time() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let now = 1_800_000_000_000;
    let clock = crate::state::launch_countdown_clock(now);
    let decode = |bytes: Vec<u8>| -> (u64, u64) {
        (
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u64::from_le_bytes(bytes[8..].try_into().unwrap()),
        )
    };
    let expected = (17, (now + 30_000) as u64);
    assert_eq!(
        decode(daq_log_clock_payload(17, &clock, now, now).unwrap()),
        expected
    );
    assert_eq!(
        decode(daq_log_clock_payload(17, &clock, now + 50_000, now + 50_000).unwrap()),
        expected
    );
    let pilot = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now + 10_000),
        duration_ms: None,
    };
    assert_eq!(
        decode(daq_log_clock_payload(17, &pilot, now + 10_000, now + 10_000).unwrap()),
        expected
    );
    assert_eq!(
        decode(daq_log_clock_payload(17, &LaunchClockMsg::idle(), now, now).unwrap()),
        (0, 0)
    );
    assert!(daq_log_clock_payload(0, &clock, now, now).is_err());
    assert!(daq_log_clock_payload(17, &crate::state::launch_countdown_clock(0), 0, 0).is_err());
}

#[test]
fn model_virtual_utc_deadline_is_stable_across_pause_and_late_ascent() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let epoch = 1_767_225_600_000i64;
    let start = epoch + 100_000;
    let clock = crate::state::launch_countdown_clock(start);
    let deadline = |clock: &LaunchClockMsg, now: i64| {
        let bytes = daq_log_clock_payload(17, clock, now, now).unwrap();
        u64::from_le_bytes(bytes[8..].try_into().unwrap())
    };
    let expected = (start + 30_000) as u64;
    assert_eq!(deadline(&clock, start), expected);
    assert_eq!(deadline(&clock, start + 833), expected);
    assert_eq!(deadline(&clock, start + 833), expected); // paused model
    let ascent = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(start + 10_000),
        duration_ms: None,
    };
    assert_eq!(deadline(&ascent, start + 10_000), expected);
    assert_eq!(deadline(&ascent, start + 12_500), expected);
}

#[test]
fn daq_revision_survives_restart_wall_rollback_and_replay_without_restamping() {
    crate::telemetry_schema::initialize().unwrap();
    let path = std::env::temp_dir().join(format!(
        "daq-revisions-{}-{}.json",
        std::process::id(),
        rand::random::<u64>()
    ));
    let pair = [10, 1_800_000_030_000];
    let mut first = VariableStore::new(path.clone());
    let initial = commit_daq_clock_pair(&mut first, pair, 1_800_000_000_000).unwrap();
    let original = fs::read(&path).unwrap();
    let mut restarted = VariableStore::new(path.clone());
    assert_eq!(restarted.values.daq_log_clock_stamp, initial);
    let blocker = path.with_extension("json.tmp");
    fs::create_dir(&blocker).unwrap();
    assert_eq!(
        commit_daq_clock_pair(&mut restarted, pair, initial + 99999).unwrap(),
        initial
    );
    assert_eq!(fs::read(&path).unwrap(), original); // identical replay needs no write
    fs::remove_dir(&blocker).unwrap();
    let later_t0 = [10, pair[1] + 5000];
    let correction = commit_daq_clock_pair(&mut restarted, later_t0, initial - 10000).unwrap();
    assert_eq!(correction, initial + 1); // wall clock went backwards
    let reset = commit_daq_clock_pair(&mut restarted, [0, 0], 0).unwrap();
    assert_eq!(reset, correction + 1);
    let mut second_restart = VariableStore::new(path.clone());
    assert_eq!(second_restart.values.daq_log_last_session, 10);
    assert_eq!(second_restart.values.daq_log_clock, [0, 0]);
    let next = commit_daq_clock_pair(&mut second_restart, [11, pair[1] + 30000], 0).unwrap();
    assert_eq!(next, reset + 1);
    for _ in 0..3 {
        let replay = daq_log_clock_packet(second_restart.values.daq_log_clock, next).unwrap();
        assert_eq!(replay.timestamp(), next);
        assert_eq!(replay.payload().len(), 16);
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn daq_revision_upgrade_and_overflow_are_atomic() {
    let path = std::env::temp_dir().join(format!(
        "daq-revision-atomic-{}-{}.json",
        std::process::id(),
        rand::random::<u64>()
    ));
    fs::write(
        &path,
        r#"{"daq_log_clock":[7,1800000030000],"daq_log_last_session":7}"#,
    )
    .unwrap();
    let mut legacy = VariableStore::new(path.clone());
    assert_eq!(legacy.values.daq_log_clock_stamp, 0);
    assert_eq!(
        commit_daq_clock_pair(&mut legacy, [7, 1_800_000_030_000], 1234).unwrap(),
        1234
    );
    let mut maximum = legacy.values;
    maximum.daq_log_clock_stamp = u64::MAX;
    legacy.commit(maximum).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(commit_daq_clock_pair(&mut legacy, [0, 0], 0).is_err());
    assert_eq!(legacy.values, maximum);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        commit_daq_clock_pair(&mut legacy, maximum.daq_log_clock, 0).unwrap(),
        u64::MAX
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn journal_daq_snapshot_restore_preserves_literal_revision_and_refuses_conflict() {
    let path = std::env::temp_dir().join(format!(
        "daq-journal-restore-{}-{}.json",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut missing = VariableStore::new(path.clone());
    let pair = [17, 1_800_000_030_000];
    assert!(restore_daq_clock_snapshot(&mut missing, pair, 4321).unwrap());
    assert_eq!(missing.values.daq_log_clock_stamp, 4321);
    assert_eq!(VariableStore::new(path.clone()).values, missing.values);
    assert!(!restore_daq_clock_snapshot(&mut missing, pair, 4321).unwrap());
    assert!(restore_daq_clock_snapshot(&mut missing, [0, 0], 4322).is_err());
    assert!(restore_daq_clock_snapshot(&mut missing, pair, 4320).is_err());
    assert_eq!(missing.values.daq_log_clock, pair);
    assert!(restore_daq_clock_snapshot(&mut missing, pair, 0).is_err());
    fs::remove_file(path).unwrap();
}

#[test]
fn daq_launch_cache_survives_groundstation_restart_without_extending_run() {
    let path = std::env::temp_dir().join(format!("gs-daq-clock-{}.json", std::process::id()));
    let values = PersistentVariables {
        daq_log_clock: [123, 1_800_000_130_000],
        ..Default::default()
    };
    persist(&path, values).unwrap();
    assert_eq!(load(&path).daq_log_clock, values.daq_log_clock);
    persist(&path, PersistentVariables::default()).unwrap();
    assert_eq!(load(&path).daq_log_clock, [0, 0]);
    fs::remove_file(path).unwrap();
}

#[test]
fn daq_retained_launch_clock_recovers_after_either_router_restarts() {
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("DAQ_LOG_CLOCK");
    let ground_link: Arc<Mutex<Option<Arc<Router>>>> = Default::default();
    let daq_link: Arc<Mutex<Option<Arc<Router>>>> = Default::default();
    let observed: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let revisions: Arc<Mutex<Vec<u64>>> = Default::default();
    let saved_revision = std::sync::atomic::AtomicU64::new(1_800_000_000_000);
    let expected: Vec<u8> = [123u64.to_le_bytes(), 1_800_000_130_000u64.to_le_bytes()].concat();
    let make_ground = || {
        let r = Arc::new(Router::new(RouterConfig::new([]).with_sender("GS")));
        r.enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
            .unwrap();
        r.seed_managed_variable(
            daq_log_clock_packet(
                [123, 1_800_000_130_000],
                saved_revision.load(Ordering::Relaxed),
            )
            .unwrap(),
        )
        .unwrap();
        let link = daq_link.clone();
        r.add_side_packet("fill", move |p| {
            let receiver = link.lock().unwrap().clone();
            receiver.map_or(Ok(()), |r| r.rx_from_side(p, 0))
        });
        r
    };
    let make_daq = || {
        let r = Arc::new(Router::new(RouterConfig::new([]).with_sender("DAQ")));
        r.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
            .unwrap();
        let observations = observed.clone();
        let stamps = revisions.clone();
        r.on_network_variable_update(ty, move |p| {
            observations.lock().unwrap().push(p.payload().to_vec());
            stamps.lock().unwrap().push(p.timestamp());
            Ok(())
        })
        .unwrap();
        let link = ground_link.clone();
        r.add_side_packet("can", move |p| {
            let receiver = link.lock().unwrap().clone();
            receiver.map_or(Ok(()), |r| r.rx_from_side(p, 0))
        });
        r
    };
    let mut ground = make_ground();
    let mut daq = make_daq();
    for round in 0..3 {
        if round == 1 {
            *ground_link.lock().unwrap() = None;
            ground = make_ground();
        }
        if round == 2 {
            *daq_link.lock().unwrap() = None;
            daq = make_daq();
        }
        *ground_link.lock().unwrap() = Some(ground.clone());
        *daq_link.lock().unwrap() = Some(daq.clone());
        if round == 2 {
            observed.lock().unwrap().clear();
        }
        ground.announce_discovery().unwrap();
        daq.announce_discovery().unwrap();
        daq.request_managed_variable(ty).unwrap();
        for _ in 0..32 {
            ground.process_all_queues().unwrap();
            daq.process_all_queues().unwrap();
        }
        assert_eq!(
            observed.lock().unwrap().last(),
            Some(&expected),
            "restart round {round}"
        );
        assert_eq!(
            revisions.lock().unwrap().last().copied(),
            Some(saved_revision.load(Ordering::Relaxed)),
            "replay must keep the saved revision"
        );
        // Also prove the new GS instance can deliver a changed clock, not
        // merely that DAQ still remembers the value from before restart.
        let changed: Vec<u8> = [124u64.to_le_bytes(), 1_800_000_140_000u64.to_le_bytes()].concat();
        ground
            .set_network_variable(
                daq_log_clock_packet(
                    [124, 1_800_000_140_000],
                    saved_revision.fetch_add(1, Ordering::Relaxed) + 1,
                )
                .unwrap(),
            )
            .unwrap();
        for _ in 0..32 {
            ground.process_all_queues().unwrap();
            daq.process_all_queues().unwrap();
        }
        assert_eq!(observed.lock().unwrap().last(), Some(&changed));
        std::thread::sleep(std::time::Duration::from_millis(2));
        ground
            .set_network_variable(
                daq_log_clock_packet(
                    [123, 1_800_000_130_000],
                    saved_revision.fetch_add(1, Ordering::Relaxed) + 1,
                )
                .unwrap(),
            )
            .unwrap();
        for _ in 0..32 {
            ground.process_all_queues().unwrap();
            daq.process_all_queues().unwrap();
        }
    }
    // Release simulated cable endpoints; callbacks must not leak routers.
    *ground_link.lock().unwrap() = None;
    *daq_link.lock().unwrap() = None;
}

#[test]
fn legacy_rate_cache_preserves_only_runtime_settings() {
    let values: PersistentVariables = serde_json::from_str(
        r#"{"av_bay_underglow":true,"flight_buzzer":true,"flight_state":6,"rf_telemetry_rate_hz":2,"fc_telemetry_rate_hz":4}"#,
    ).unwrap();
    assert!(values.av_bay_underglow);
    assert!(values.flight_buzzer);
    assert_eq!(values.flight_state, 6);
    let saved = serde_json::to_value(values).unwrap();
    assert!(saved.get("rf_telemetry_rate_hz").is_none());
    assert!(saved.get("fc_telemetry_rate_hz").is_none());
}

#[test]
fn missing_cache_defaults_to_off() {
    let path = std::env::temp_dir().join(format!(
        "gs26-missing-network-vars-{}.json",
        std::process::id()
    ));
    assert!(!load(&path).av_bay_underglow);
}

#[test]
fn persisted_cache_round_trips() {
    let path = std::env::temp_dir().join(format!("gs26-network-vars-{}.json", std::process::id()));
    persist(
        &path,
        PersistentVariables {
            av_bay_underglow: true,
            flight_buzzer: true,
            flight_state: 6,
            flight_state_stamp: 0,
            flight_state_epoch: 0,
            daq_log_clock: [0, 0],
            daq_log_clock_stamp: 0,
            daq_log_last_session: 0,
        },
    )
    .unwrap();
    assert!(load(&path).av_bay_underglow);
    assert!(load(&path).flight_buzzer);
    assert_eq!(load(&path).flight_state, 6);
    fs::remove_file(path).unwrap();
}

#[test]
fn persisted_toggle_survives_two_process_style_reloads() {
    let path = std::env::temp_dir().join(format!(
        "gs26-network-vars-toggle-{}.json",
        std::process::id()
    ));
    persist(
        &path,
        PersistentVariables {
            av_bay_underglow: true,
            ..Default::default()
        },
    )
    .unwrap();

    let mut first_restart = VariableStore::new(path.clone());
    assert!(!toggle_persisted(&mut first_restart).unwrap());
    assert!(!load(&path).av_bay_underglow);

    let mut second_restart = VariableStore::new(path.clone());
    assert!(toggle_persisted(&mut second_restart).unwrap());
    assert!(load(&path).av_bay_underglow);
    fs::remove_file(path).unwrap();
}

#[test]
fn flight_state_changes_survive_process_style_reloads() {
    let path = std::env::temp_dir().join(format!(
        "gs26-flight-state-restarts-{}.json",
        std::process::id()
    ));
    persist(&path, PersistentVariables::default()).unwrap();

    for expected in [1, 0, 1] {
        let mut restarted = VariableStore::new(path.clone());
        set_persisted_flight_state(&mut restarted, expected).unwrap();
        assert_eq!(load(&path).flight_state, expected);
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn corrupt_out_of_range_flight_state_fails_safe() {
    let path = std::env::temp_dir().join(format!(
        "gs26-invalid-flight-state-{}.json",
        std::process::id()
    ));
    fs::write(&path, br#"{"flight_state":255}"#).unwrap();
    assert_eq!(load(&path).flight_state, 0);
    fs::remove_file(path).unwrap();
}

#[test]
fn network_variable_reaches_a_read_only_avionics_peer() {
    crate::telemetry_schema::initialize().unwrap();
    let source = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let peer = Arc::new(Router::new(RouterConfig::new([]).with_sender("RF")));
    let ty = crate::telemetry_schema::data_type(UNDERGLOW_TYPE);
    source
        .enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();

    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_callback = observed.clone();
    peer.on_network_variable_update(ty, move |packet| {
        observed_callback
            .lock()
            .unwrap()
            .push(packet.payload().to_vec());
        Ok(())
    })
    .unwrap();

    let peer_rx = peer.clone();
    source.add_side_packet("to-rf", move |packet| peer_rx.rx_from_side(packet, 0));
    let source_rx = source.clone();
    peer.add_side_packet("to-gs", move |packet| source_rx.rx_from_side(packet, 0));

    source
        .set_network_variable(packet(UNDERGLOW_TYPE, "AV_BAY_UNDERGLOW_OWNER", 1).unwrap())
        .unwrap();
    source.process_all_queues().unwrap();
    peer.process_all_queues().unwrap();
    assert_eq!(*observed.lock().unwrap(), vec![vec![1]]);
}

#[test]
fn cosmetic_variables_confirm_from_any_network_publisher_without_an_owner_board() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "cosmetic_variables_confirm_from_any_network_publisher_without_an_owner_board",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let gs = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    initialize_for_role_seed(&gs, false, false).unwrap();
    for output in NetworkOutput::ALL {
        output.commit_requested(true).unwrap();
        let view = network_output_view(output);
        assert_eq!(
            (view.requested, view.confirmed, view.readback_seen),
            (true, None, false),
            "{output:?}: no network value yet means waiting for network confirmation"
        );
    }
    // No owner board ever reports; a relay that is not the RF Board or
    // FC publishes the values the GS asked for.
    let relay = Arc::new(Router::new(RouterConfig::new([]).with_sender("GW")));
    for output in NetworkOutput::ALL {
        relay
            .enable_network_variable(
                crate::telemetry_schema::data_type(output.data_type()),
                NetworkVariablePermissions::READ_WRITE,
            )
            .unwrap();
    }
    let gs_side = gs.add_side_packet("to-gw", |_| Ok(()));
    let gs_rx = gs.clone();
    relay.add_side_packet("to-gs", move |packet| gs_rx.rx_from_side(packet, gs_side));
    let publish = |output: NetworkOutput, value: u8| {
        relay
            .set_network_variable(packet(output.data_type(), output.endpoint(), value).unwrap())
            .unwrap();
        relay.process_all_queues().unwrap();
        gs.process_all_queues().unwrap();
    };
    publish(NetworkOutput::Underglow, 0);
    let view = network_output_view(NetworkOutput::Underglow);
    assert_eq!(
        (view.confirmed, view.readback_seen),
        (None, true),
        "different value is plain Unconfirmed"
    );
    assert!(
        reconcile_network_outputs(&gs, [0; 2], || None::<()>),
        "inbound value refreshes the controls"
    );
    for output in NetworkOutput::ALL {
        publish(output, 1);
        let view = network_output_view(output);
        assert_eq!(
            (view.confirmed, view.readback_seen),
            (Some(true), true),
            "{output:?}"
        );
    }
    // Requesting Off again is unconfirmed until the network carries Off.
    output_off_then_confirm(&gs, &publish);

    fn output_off_then_confirm(gs: &Router, publish: &dyn Fn(NetworkOutput, u8)) {
        let output = NetworkOutput::FlightBuzzer;
        let _ = set_network_output(gs, output, false, "set_flight_buzzer");
        assert_eq!(network_output_view(output).confirmed, None);
        publish(output, 0);
        assert_eq!(network_output_view(output).confirmed, Some(false));
    }
}

/// The station's underglow and buzzer writes are ordered after its earlier
/// ones on every board, also when the clock behind the stamp changes: the
/// seed and a write before network UTC carry the host wall clock, later
/// writes network UTC, and network UTC here is eleven months behind the host
/// (the simulator's 2026-01-01 epoch). The boards' SDK orders one sender's
/// updates by (epoch, timestamp), so RF, PB and FC dropped every later write.
#[test]
fn cosmetic_writes_reach_a_board_after_network_time_lands_behind_the_host_clock() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "cosmetic_writes_reach_a_board_after_network_time_lands_behind_the_host_clock",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let gs = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    initialize_for_role_seed(&gs, false, true).unwrap();
    let board = Arc::new(Router::new(RouterConfig::new([]).with_sender("RF")));
    let observed = Arc::new(Mutex::new(Vec::new()));
    for output in NetworkOutput::ALL {
        let ty = crate::telemetry_schema::data_type(output.data_type());
        board
            .enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
            .unwrap();
        let observed = observed.clone();
        board
            .on_network_variable_update(ty, move |packet| {
                observed.lock().unwrap().push((output, packet.payload()[0]));
                Ok(())
            })
            .unwrap();
    }
    let board_rx = board.clone();
    gs.add_side_packet("to-rf", move |packet| board_rx.rx_from_side(packet, 0));
    let gs_rx = gs.clone();
    board.add_side_packet("to-gs", move |packet| gs_rx.rx_from_side(packet, 0));
    let deliver = || {
        gs.process_all_queues().unwrap();
        board.process_all_queues().unwrap();
        gs.process_all_queues().unwrap();
    };
    assert!(gs.network_time_ms().is_none());
    for output in NetworkOutput::ALL {
        set_network_output(&gs, output, true, "startup").unwrap();
    }
    deliver();
    let wall_ms = get_current_timestamp_ms();
    gs.try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
        1_767_225_600_000,
    ))
    .unwrap();
    assert!(gs.network_time_ms().unwrap() + 86_400_000 < wall_ms);
    for value in [false, true] {
        for output in NetworkOutput::ALL {
            set_network_output(&gs, output, value, "round").unwrap();
        }
        deliver();
    }
    let observed = observed.lock().unwrap();
    for output in NetworkOutput::ALL {
        let values: Vec<u8> = observed
            .iter()
            .filter(|(seen, _)| *seen == output)
            .map(|(_, value)| *value)
            .collect();
        assert_eq!(values, vec![1, 0, 1], "{output:?}");
    }
}

#[test]
fn a_cosmetic_write_stamp_orders_after_the_stations_own_latest_value() {
    crate::telemetry_schema::initialize().unwrap();
    let own = |epoch: u16, ms: u64| {
        packet_bytes_at(
            UNDERGLOW_TYPE,
            "AV_BAY_UNDERGLOW_OWNER",
            Arc::from([1u8]),
            ms,
        )
        .unwrap()
        .with_time_epoch(epoch)
    };
    let fresh = Stamp::new(0, 1_767_225_600_000);
    // No earlier value, or an older one: the control stamp as it is.
    assert_eq!(rising_output_stamp(fresh, None), fresh);
    assert_eq!(
        rising_output_stamp(fresh, Some(&own(0, 1_767_225_599_000))),
        fresh
    );
    // A later epoch orders first, whatever its timestamp.
    let stepped = Stamp::new(1, 5);
    assert_eq!(
        rising_output_stamp(stepped, Some(&own(0, 1_796_000_000_000))),
        stepped
    );
    // Not after the station's own value: just after it, in its epoch.
    assert_eq!(
        rising_output_stamp(fresh, Some(&own(0, 1_796_000_000_000))),
        Stamp::new(0, 1_796_000_000_001)
    );
    assert_eq!(
        rising_output_stamp(fresh, Some(&own(0, 1_767_225_600_000))),
        Stamp::new(0, 1_767_225_600_001)
    );
    assert_eq!(
        rising_output_stamp(Stamp::new(1, 9), Some(&own(2, 3))),
        Stamp::new(2, 4)
    );
}

#[test]
fn fc_health_outputs_are_read_only_from_the_tagged_word() {
    let mut words = [0u32; 24];
    words[0] = 1;
    words[4] = 1000;
    assert_eq!(
        fc_outputs_from_health(&words),
        [None, None],
        "FC 13de2ca: no tag, no readback"
    );
    words[14] = (FC_OUTPUTS_TAG << 16) | 1 | 4 | 8;
    assert_eq!(fc_outputs_from_health(&words), [Some(true), Some(false)]);
    words[14] = (FC_OUTPUTS_TAG << 16) | 1 | 2;
    assert_eq!(
        fc_outputs_from_health(&words),
        [None, None],
        "a restored value is not a network write"
    );
    words[14] = (FC_OUTPUTS_TAG << 16) | 2 | 8;
    words[1] = 8;
    assert_eq!(
        fc_outputs_from_health(&words),
        [None, None],
        "word 14 is a UART counter here"
    );
    words[1] = 0;
    assert_eq!(fc_outputs_from_health(&words), [None, Some(true)]);
    assert_eq!(fc_outputs_from_health(&words[..23]), [None, None]);
}

/// Bench 2026-11-11: the FC applied every underglow write (ST-Link
/// counters) but the GS confirmed none, because the end-to-end ACK was
/// lost on the busy radio. The FC's own health report confirms it.
#[test]
fn cosmetic_variables_confirm_from_the_fc_health_report() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "cosmetic_variables_confirm_from_the_fc_health_report",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let gs = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    initialize_for_role_seed(&gs, false, false).unwrap();
    NetworkOutput::Underglow.commit_requested(true).unwrap();
    NetworkOutput::FlightBuzzer.commit_requested(false).unwrap();
    let _ = set_network_output(&gs, NetworkOutput::Underglow, true, "set_underglow");
    let _ = set_network_output(&gs, NetworkOutput::FlightBuzzer, false, "set_flight_buzzer");
    for output in NetworkOutput::ALL {
        assert_eq!(
            network_output_view(output).confirmed,
            None,
            "{output:?}: the ACK never came back"
        );
    }
    let mut words = [0u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[14] = (FC_OUTPUTS_TAG << 16) | 1 | 4 | 8;
    observe_fc_health_outputs(&words);
    assert_eq!(
        network_output_view(NetworkOutput::Underglow).confirmed,
        Some(true)
    );
    assert_eq!(
        network_output_view(NetworkOutput::FlightBuzzer).confirmed,
        Some(false)
    );
    // The FC reports a different value: no longer confirmed.
    words[14] = (FC_OUTPUTS_TAG << 16) | 4;
    observe_fc_health_outputs(&words);
    assert_eq!(
        network_output_view(NetworkOutput::Underglow).confirmed,
        None
    );
}

#[test]
fn flight_buzzer_targets_only_the_discovered_flight_controller() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = packet(FLIGHT_BUZZER_TYPE, "FLIGHT_CONTROLLER", 1).unwrap();
    assert_eq!(
        packet.endpoints(),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")]
    );
    assert_eq!(packet.payload(), &[1]);
}

#[test]
fn kg50_calibration_packet_has_separate_type_and_tare() {
    crate::telemetry_schema::initialize().unwrap();
    let mut cfg = crate::loadcell::LoadcellCalibrationFile::default();
    cfg.extra_channels.insert(
        "kg50".into(),
        crate::loadcell::GenericCalibrationChannel {
            linear: crate::loadcell::ChannelLinear {
                m: Some(2.0),
                b: Some(1.0),
            },
            zero_raw: Some(3.0),
            ..Default::default()
        },
    );
    let packet = kg50_calibration_packet(&cfg).unwrap();
    assert_eq!(
        packet.data_type(),
        crate::telemetry_schema::data_type("DAQ_KG50_CALIBRATION")
    );
    assert_eq!(
        packet.endpoints(),
        &[crate::telemetry_schema::endpoint("SD_CARD")]
    );
    let decoded: Vec<f32> = packet
        .payload()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    assert_eq!(decoded, vec![1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 7.0]);
    assert_eq!(calibration_packet(&cfg).unwrap().payload().len(), 16);
}

#[test]
fn daq_calibration_packet_contains_all_linear_coefficients() {
    crate::telemetry_schema::initialize().unwrap();
    let mut cfg = crate::loadcell::LoadcellCalibrationFile::default();
    cfg.ch1.m = Some(2.0);
    cfg.ch1.b = Some(-3.0);
    cfg.iadc.m = Some(4.5);
    cfg.iadc.b = Some(6.0);
    let packet = calibration_packet(&cfg).unwrap();
    let decoded: Vec<f32> = packet
        .payload()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    assert_eq!(decoded, vec![2.0, -3.0, 4.5, 6.0]);
}

#[test]
fn rrls_startup_has_no_gs_owned_defaults_and_cannot_publish_controls() {
    crate::telemetry_schema::initialize().unwrap();
    let observer = Router::new(RouterConfig::new([]).with_sender("RRLS"));
    initialize_for_role(&observer, true).unwrap();
    for name in [UNDERGLOW_TYPE, FLIGHT_BUZZER_TYPE, FLIGHT_STATE_TYPE] {
        let ty = crate::telemetry_schema::data_type(name);
        assert!(observer.get_cached_network_variable(ty).unwrap().is_none());
    }
    assert!(
        observer
            .set_network_variable(packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 0).unwrap())
            .is_err()
    );
    observer.process_all_queues().unwrap();
    assert!(
        observer
            .get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
            .unwrap()
            .is_none()
    );
}

#[test]
fn flight_state_network_variable_reaches_a_read_only_avionics_peer() {
    crate::telemetry_schema::initialize().unwrap();
    let source = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let peer = Arc::new(Router::new(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            |_packet| Ok(()),
        )])
        .with_sender("FC"),
    ));
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    source
        .enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();

    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_callback = observed.clone();
    peer.on_network_variable_update(ty, move |packet| {
        observed_callback.lock().unwrap().push(packet.payload()[0]);
        Ok(())
    })
    .unwrap();
    let peer_rx = peer.clone();
    source.add_side_packet("to-fc", move |packet| peer_rx.rx_from_side(packet, 0));
    let source_rx = source.clone();
    peer.add_side_packet("to-gs", move |packet| source_rx.rx_from_side(packet, 0));

    for state in [1, 0, 1] {
        std::thread::sleep(std::time::Duration::from_millis(2));
        source
            .set_network_variable(packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", state).unwrap())
            .unwrap();
        source.process_all_queues().unwrap();
        peer.process_all_queues().unwrap();
    }
    assert_eq!(*observed.lock().unwrap(), vec![1, 0, 1]);
}
