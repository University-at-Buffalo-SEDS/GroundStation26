use super::*;
/// A real source and DAQ-style read-only reader joined by discovery.
fn kg50_input_pair(apply: impl Fn(u8) + Send + Sync + 'static) -> (Arc<Router>, Arc<Router>) {
    use sedsnet::router::RouterConfig;
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("DAQ_KG50_INPUT");
    let source = Arc::new(Router::new(RouterConfig::new([]).with_sender("GS")));
    source
        .enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let peer = Arc::new(Router::new(RouterConfig::new([]).with_sender("DAQ")));
    peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    peer.on_network_variable_update(ty, move |packet| {
        apply(packet.payload()[0]);
        Ok(())
    })
    .unwrap();
    let target = peer.clone();
    source.add_side_packed("rocket_comms", move |bytes| {
        target.rx_packed_from_side(bytes, 0)
    });
    let target = source.clone();
    peer.add_side_packed("GS", move |bytes| target.rx_packed_from_side(bytes, 0));
    peer.announce_discovery().unwrap();
    source.announce_discovery().unwrap();
    kg50_input_pump(&source, &peer);
    (source, peer)
}
fn kg50_input_pump(source: &Router, peer: &Router) {
    for _ in 0..30 {
        source.process_all_queues().unwrap();
        peer.process_all_queues().unwrap();
    }
}
#[test]
fn kg50_input_survives_a_station_clock_stepping_backwards() {
    const NAME: &str = "network_variables::persistence_callback_tests::kg50_input_survives_a_station_clock_stepping_backwards";
    if !isolated(NAME) {
        return;
    }
    let applied = Arc::new(Mutex::new(Vec::new()));
    let sink = applied.clone();
    let (source, peer) = kg50_input_pair(move |input| sink.lock().unwrap().push(input));
    let mut cfg = crate::loadcell::LoadcellCalibrationFile {
        kg50_input: crate::loadcell::Kg50Input::P6Differential,
        kg50_input_stamp_ms: u64::MAX / 2,
        ..Default::default()
    };
    set_daq_kg50_input(&source, &cfg).unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![1]);
    // The wall clock is far behind this revision, as after a station reboot.
    // A value stamped with the clock is the failure this stamp prevents.
    source
        .set_network_variable(packet("DAQ_KG50_INPUT", "SD_CARD", 0).unwrap())
        .unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![1]);
    // Re-sending the same revision still reaches the application.
    set_daq_kg50_input(&source, &cfg).unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![1, 1]);
    cfg.kg50_input = crate::loadcell::Kg50Input::Amp2;
    set_daq_kg50_input(&source, &cfg).unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![1, 1, 0]);
}
/// A board on the SDK's same-sender timestamp order (every DAQ firmware
/// up to 8ce1685) that cached a stray newer AMP2 write from "GS" drops the
/// station's older-stamped P6 selection, yet acknowledges it. Re-stamping
/// with the wall clock converges only when the stray stamp is in the past.
#[test]
fn a_restamped_selection_outranks_a_stray_newer_value_only_from_the_past() {
    const NAME: &str = "network_variables::persistence_callback_tests::a_restamped_selection_outranks_a_stray_newer_value_only_from_the_past";
    if !isolated(NAME) {
        return;
    }
    let applied = Arc::new(Mutex::new(Vec::new()));
    let sink = applied.clone();
    let (source, peer) = kg50_input_pair(move |input| sink.lock().unwrap().push(input));
    let stray = crate::loadcell::LoadcellCalibrationFile {
        kg50_input: crate::loadcell::Kg50Input::Amp2,
        kg50_input_stamp_ms: 2_000_000,
        ..Default::default()
    };
    set_daq_kg50_input(&source, &stray).unwrap();
    kg50_input_pump(&source, &peer);
    let mut cfg = crate::loadcell::LoadcellCalibrationFile {
        kg50_input: crate::loadcell::Kg50Input::P6Differential,
        kg50_input_stamp_ms: 1_000_000,
        ..Default::default()
    };
    for _ in 0..3 {
        set_daq_kg50_input(&source, &cfg).unwrap();
        kg50_input_pump(&source, &peer);
    }
    assert_eq!(
        *applied.lock().unwrap(),
        vec![0],
        "older stamp never applies"
    );
    // Station clock behind the stray stamp: the re-stamp still loses.
    cfg.kg50_input_stamp_ms = 1_999_999;
    set_daq_kg50_input(&source, &cfg).unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![0]);
    // Wall clock past the stray stamp: the re-stamped selection applies.
    cfg.kg50_input_stamp_ms = 2_000_100;
    set_daq_kg50_input(&source, &cfg).unwrap();
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![0, 1]);
}
#[test]
fn unusable_amp2_coefficients_do_not_hold_back_the_kg50_input() {
    const NAME: &str = "network_variables::persistence_callback_tests::unusable_amp2_coefficients_do_not_hold_back_the_kg50_input";
    if !isolated(NAME) {
        return;
    }
    let applied = Arc::new(Mutex::new(Vec::new()));
    let sink = applied.clone();
    let (source, peer) = kg50_input_pair(move |input| sink.lock().unwrap().push(input));
    for name in [
        DAQ_CALIBRATION_TYPE,
        DAQ_KG50_CALIBRATION_TYPE,
        "DAQ_THERMAL_CALIBRATION",
        "DAQ_FILTER_CALIBRATION",
    ] {
        source
            .enable_network_variable(
                crate::telemetry_schema::data_type(name),
                NetworkVariablePermissions::READ_WRITE,
            )
            .unwrap();
    }
    let mut cfg = crate::loadcell::LoadcellCalibrationFile {
        kg50_input_stamp_ms: 10,
        ..Default::default()
    };
    crate::loadcell::switch_kg50_input(&mut cfg, crate::loadcell::Kg50Input::P6Differential);
    // The stored AMP2 profile is what DAQ's SD calibration is built from.
    cfg.kg50_input_profiles.insert(
        "amp2".into(),
        serde_json::from_value(serde_json::json!({
            "channel": {"linear": {"m": 1.0, "b": 0.0}, "fit": {"type": "poly2", "a": null, "b": null, "c": null, "d": null, "e": null, "x0": null}},
            "thermal": null, "noise": null, "captures": []
        }))
        .unwrap(),
    );
    let error = set_daq_calibration(&source, &cfg).unwrap_err();
    assert!(error.to_string().contains("polynomial"), "{error}");
    kg50_input_pump(&source, &peer);
    assert_eq!(*applied.lock().unwrap(), vec![1]);
}
#[test]
fn bootstrap_cache_without_discovered_readers_is_not_an_operational_receipt() {
    const NAME: &str = "network_variables::persistence_callback_tests::bootstrap_cache_without_discovered_readers_is_not_an_operational_receipt";
    if !isolated(NAME) {
        return;
    }
    use sedsnet::router::RouterConfig;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    crate::telemetry_schema::initialize().unwrap();
    let names = [
        FLIGHT_STATE_TYPE,
        UNDERGLOW_TYPE,
        FLIGHT_BUZZER_TYPE,
        DAQ_CALIBRATION_TYPE,
        DAQ_KG50_CALIBRATION_TYPE,
        "DAQ_LOG_CLOCK",
        "DAQ_THERMAL_CALIBRATION",
        "DAQ_FILTER_CALIBRATION",
        "DAQ_KG50_INPUT",
        DAQ_MCP_REFERENCE_TYPE,
    ];
    let now = Arc::new(AtomicU64::new(0));
    let clock = now.clone();
    let source = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        Box::new(move || clock.load(Ordering::Relaxed)),
    ));
    initialize_for_role(&source, false).unwrap();
    let clock = now.clone();
    let peer = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("DAQ"),
        Box::new(move || clock.load(Ordering::Relaxed)),
    ));
    for name in names {
        peer.enable_network_variable(
            crate::telemetry_schema::data_type(name),
            NetworkVariablePermissions::READ_ONLY,
        )
        .unwrap();
    }
    // Phase0 matches real bootstrap: sides exist, no RX worker/discovery yet.
    let phase = Arc::new(AtomicU8::new(0));
    let held = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let delivery_phase = phase.clone();
    let received = held.clone();
    let target = peer.clone();
    source.add_side_packed("rocket_comms", move |bytes| {
        match delivery_phase.load(Ordering::Relaxed) {
            0 => Ok(()),
            1 => target.rx_packed_from_side(bytes, 0),
            _ => {
                received.lock().unwrap().push(bytes.to_vec());
                Ok(())
            }
        }
    });
    source.add_side_packed("umbilical_comms", |_| Ok(()));
    let target = source.clone();
    peer.add_side_packed("GS", move |bytes| target.rx_packed_from_side(bytes, 0));
    assert_eq!(source.export_runtime_stats().sides.len(), 2);
    assert!(
        source
            .export_topology()
            .routes
            .iter()
            .all(|route| route.announcers.is_empty())
    );
    crate::qualification_requests::prime_initial_cache(&source, || {
        let expected = if std::env::var("GS_SIM_POLICY_CORRECT_CONTROLS").as_deref() == Ok("1")
            && std::env::var("GS_SIM_TRACE_API_REQUESTS").as_deref() == Ok("1")
        {
            Some(1)
        } else {
            None
        };
        assert_eq!(
            crate::qualification_requests::bootstrap_phase_for_test(),
            expected
        );
        assert_eq!(
            std::thread::spawn(crate::qualification_requests::bootstrap_phase_for_test)
                .join()
                .unwrap(),
            None,
            "other threads must never inherit bootstrap exception"
        );
        publish_current(&source)
    })
    .unwrap();
    assert_eq!(
        crate::qualification_requests::bootstrap_phase_for_test(),
        None,
        "phase must seal before any operational setter"
    );
    let bootstrap: Vec<_> = names
        .iter()
        .filter_map(|name| {
            source
                .get_cached_network_variable(crate::telemetry_schema::data_type(name))
                .unwrap()
                .map(|packet| (*name, packet))
        })
        .collect();
    assert_eq!(bootstrap.len(), 9);
    assert!(
        source
            .get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
            .unwrap()
            .is_none(),
        "unknown-origin default must not create a managed state owner"
    );
    assert!(source.export_reliable_pending_stats().is_empty());
    println!(
        "LIFECYCLE_BOOT cached8, unknown-origin state absent, packedSides2, knownAnnouncers0, API success, pendingOwners0; no end-to-end ACK implied"
    );
    phase.store(1, Ordering::Relaxed);
    now.store(1000, Ordering::Relaxed);
    peer.announce_discovery().unwrap();
    source.announce_discovery().unwrap();
    for _ in 0..30 {
        source.process_all_queues().unwrap();
        peer.process_all_queues().unwrap();
    }
    for (name, original) in &bootstrap {
        let ty = crate::telemetry_schema::data_type(name);
        peer.request_managed_variable(ty).unwrap();
        for _ in 0..8 {
            source.process_all_queues().unwrap();
            peer.process_all_queues().unwrap();
        }
        let value = peer.get_cached_network_variable(ty).unwrap().unwrap();
        assert_eq!(
            value.payload(),
            original.payload(),
            "bootstrap latest value {name}"
        );
        assert_eq!(
            value.packet_id(),
            original.packet_id(),
            "bootstrap identity retained {name}"
        );
    }
    assert!(
        source
            .export_topology()
            .routes
            .iter()
            .any(|route| !route.announcers.is_empty())
    );
    println!(
        "LIFECYCLE_DISCOVERY all8 known-origin/config peer caches converge to original boot PacketIDs via discovery/managed refresh; separate from operational500ms"
    );
    peer.request_managed_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
        .unwrap();
    for _ in 0..8 {
        source.process_all_queues().unwrap();
        peer.process_all_queues().unwrap();
    }
    assert!(
        peer.get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
            .unwrap()
            .is_none(),
        "GET cannot manufacture authority for unknown retained state"
    );
    phase.store(2, Ordering::Relaxed);
    now.store(1100, Ordering::Relaxed);
    crate::telemetry_task::refresh_host_network_time(&source, get_current_timestamp_ms());
    set_flight_state(&source, 1).unwrap();
    let pending = source.export_reliable_pending_stats();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].data_type,
        crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE)
    );
    assert_eq!(pending[0].pending_destinations.len(), 1);
    println!(
        "LIFECYCLE_OPERATIONAL one new State1 ID{} has one frozen owner; accepted UART-buffer bytes alone are not an ACK",
        pending[0].packet_id
    );
    phase.store(1, Ordering::Relaxed);
    for bytes in held.lock().unwrap().drain(..) {
        peer.rx_packed_from_side(&bytes, 0).unwrap();
    }
    for _ in 0..8 {
        source.process_all_queues().unwrap();
        peer.process_all_queues().unwrap();
    }
    assert!(source.export_reliable_pending_stats().is_empty());
}
#[test]
fn policy_qualified_actual_sdk_all_owner_receipts() {
    const NAME: &str = "network_variables::persistence_callback_tests::policy_qualified_actual_sdk_all_owner_receipts";
    if !isolated(NAME) {
        return;
    }
    use sedsnet::router::{EndpointHandler, RouterConfig};
    crate::telemetry_schema::initialize().unwrap();
    let clock = || Box::new(|| crate::simulation_clock_ms().unwrap_or(0));
    let source = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(),
    ));
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    for name in [FLIGHT_STATE_TYPE, UNDERGLOW_TYPE, FLIGHT_BUZZER_TYPE] {
        source
            .enable_network_variable(
                crate::telemetry_schema::data_type(name),
                NetworkVariablePermissions::READ_WRITE,
            )
            .unwrap();
    }
    let mut peers = Vec::new();
    for (side, name) in ["RF", "FC"].into_iter().enumerate() {
        let cosmetic = if name == "RF" {
            "AV_BAY_UNDERGLOW_OWNER"
        } else {
            "FLIGHT_CONTROLLER"
        };
        let handlers = [
            EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
                |_| Ok(()),
            ),
            EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint(cosmetic),
                |_| Ok(()),
            ),
        ];
        let peer = Arc::new(Router::new_with_clock(
            RouterConfig::new(handlers).with_sender(name),
            clock(),
        ));
        for kind in [FLIGHT_STATE_TYPE, UNDERGLOW_TYPE, FLIGHT_BUZZER_TYPE] {
            peer.enable_network_variable(
                crate::telemetry_schema::data_type(kind),
                NetworkVariablePermissions::READ_ONLY,
            )
            .unwrap();
        }
        let remote = peer.clone();
        source.add_side_packed(name, move |bytes| remote.rx_packed_from_side(bytes, 0));
        let primary = source.clone();
        peer.add_side_packed("GS", move |bytes| primary.rx_packed_from_side(bytes, side));
        peers.push(peer);
    }
    for p in &peers {
        p.announce_discovery().unwrap();
    }
    source.announce_discovery().unwrap();
    for _ in 0..8 {
        source.process_all_queues().unwrap();
        for p in &peers {
            p.process_all_queues().unwrap();
        }
    }
    let mut ids = std::collections::BTreeSet::new();
    let states =
        crate::qualification_requests::policy_states(crate::runtime_mode::is_hitl(), &[1, 0, 1])
            .unwrap();
    crate::telemetry_task::refresh_host_network_time(&source, get_current_timestamp_ms());
    for (round, state) in states.into_iter().enumerate() {
        crate::qualification_requests::in_controlled_round(round + 1, || {
            set_flight_state(&source, state).unwrap();
            set_underglow(&source, round != 1).unwrap();
            set_flight_buzzer(&source, round != 1).unwrap();
        });
        ids.insert(
            source
                .get_cached_network_variable(ty)
                .unwrap()
                .unwrap()
                .packet_id(),
        );
        for _ in 0..8 {
            source.process_all_queues().unwrap();
            for p in &peers {
                p.process_all_queues().unwrap();
            }
        }
        assert!(source.export_reliable_pending_stats().is_empty());
        for p in &peers {
            assert_eq!(
                p.get_cached_network_variable(ty)
                    .unwrap()
                    .unwrap()
                    .payload(),
                &[state]
            );
        }
    }
    assert_eq!(ids.len(), 3);
}
#[test]
fn policy_qualified_real_setters_publish_distinct_stable_idle_and_cosmetics() {
    const NAME: &str = "network_variables::persistence_callback_tests::policy_qualified_real_setters_publish_distinct_stable_idle_and_cosmetics";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
        Box::new(|| crate::simulation_clock_ms().unwrap_or(0)),
    );
    initialize_for_role(&router, false).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let output = sent.clone();
    router.add_side_packet("captured-owner", move |packet| {
        output.lock().unwrap().push(packet.clone());
        Ok(())
    });
    router.clear_queues();
    sent.lock().unwrap().clear();
    let states =
        crate::qualification_requests::policy_states(crate::runtime_mode::is_hitl(), &[1, 0, 1])
            .unwrap();
    crate::telemetry_task::refresh_host_network_time(&router, get_current_timestamp_ms());
    for (round, (state, enabled)) in states.iter().zip([true, false, true]).enumerate() {
        crate::qualification_requests::in_controlled_round(round + 1, || {
            set_flight_state(&router, *state).unwrap();
            set_underglow(&router, enabled).unwrap();
            set_flight_buzzer(&router, enabled).unwrap();
        });
    }
    let packets = sent.lock().unwrap();
    for (name, expected) in [
        (FLIGHT_STATE_TYPE, states),
        (UNDERGLOW_TYPE, vec![1, 0, 1]),
        (FLIGHT_BUZZER_TYPE, vec![1, 0, 1]),
    ] {
        let selected = packets
            .iter()
            .filter(|p| p.data_type() == crate::telemetry_schema::data_type(name))
            .collect::<Vec<_>>();
        assert_eq!(selected.len(), 3);
        assert_eq!(
            selected.iter().map(|p| p.payload()[0]).collect::<Vec<_>>(),
            expected
        );
        let ids = selected
            .iter()
            .map(|p| p.packet_id())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            ids.len(),
            3,
            "unchanged stableIdle must never coalesce explicit control IDs"
        );
    }
}
#[test]
fn repeated_sdk_flight_state_refreshes_keep_the_successfully_persisted_cache() {
    const CHILD: &str = "GS_NETWORK_VARIABLE_PERSISTENCE_PROOF_CHILD";
    const NAME: &str = "network_variables::persistence_callback_tests::repeated_sdk_flight_state_refreshes_keep_the_successfully_persisted_cache";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_NETWORK_VARIABLE_CACHE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("RRLS"));
    initialize_for_role(&router, true).unwrap();
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = callbacks.clone();
    router
        .on_network_variable_update(
            crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE),
            move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
    router
        .rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 1).unwrap())
        .unwrap();
    let path = store().lock().unwrap().path.clone();
    assert_eq!(load(&path).flight_state, 1);
    let mut rewrites = 0;
    let mut callback_us = Vec::new();
    for _ in 0..8 {
        let mut tagged = fs::read(&path).unwrap();
        tagged.extend_from_slice(b"     ");
        fs::write(&path, &tagged).unwrap(); // Valid JSON whitespace detects an application replacement.
        let now = std::time::Instant::now();
        router
            .rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 1).unwrap())
            .unwrap();
        callback_us.push(now.elapsed().as_micros());
        rewrites += usize::from(fs::read(&path).unwrap() != tagged);
    }
    println!(
        "PERSISTENCE_PROOF {}",
        serde_json::json!({"callbacks":callbacks.load(Ordering::SeqCst),"same_state_refreshes":8,"redundant_replacements":rewrites,"callback_us":callback_us})
    );
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        9,
        "exercise actual unchanged SDK notifications"
    );
    assert_eq!(
        rewrites, 0,
        "successfully durable same-state refreshes must not rewrite the JSON cache"
    );
    // A same-value durable refresh must not even attempt the write path.
    // A directory at the exact temporary-file name deterministically rejects writes.
    let temporary = path.with_extension("json.tmp");
    fs::create_dir(&temporary).unwrap();
    router
        .rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 1).unwrap())
        .unwrap();
    let failed = router.rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 2).unwrap());
    assert!(
        failed.is_err(),
        "changed update must retain the existing SDK persistence failure"
    );
    assert_eq!(
        flight_state(),
        1,
        "failed rename/write must not publish an uncommitted in-memory value"
    );
    assert_eq!(load(&path).flight_state, 1);
    fs::remove_dir(&temporary).unwrap();
    router
        .rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", 2).unwrap())
        .unwrap();
    assert_eq!(
        flight_state(),
        2,
        "same incoming value must retry after IO recovers"
    );
    assert_eq!(load(&path).flight_state, 2);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

fn isolated(name: &str) -> bool {
    const CHILD: &str = "GS_VARIABLE_COMMIT_ISOLATED_TEST";
    if std::env::var(CHILD).ok().as_deref() == Some(name) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env_remove("GS_NETWORK_VARIABLE_CACHE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn admitted_launch_managed_callback_before_cas_is_idempotent_and_never_overwrites_newer_state() {
    const NAME: &str = "network_variables::persistence_callback_tests::admitted_launch_managed_callback_before_cas_is_idempotent_and_never_overwrites_newer_state";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            |_| Ok(()),
        )])
        .with_sender("GS"),
    );
    crate::telemetry_task::refresh_host_network_time(&router, get_current_timestamp_ms());
    initialize_for_role(&router, false).unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let prepared = prepare_launch_state(&router).unwrap();
    let baseline = automatic_idle_test_snapshot();
    let before = router.queue_counters()[2];
    router.tx_queue(prepared.packet.clone()).unwrap();
    assert_eq!(
        router.queue_counters()[2],
        before + 1,
        "original packet acquired an actual queue owner"
    );
    router.process_all_queues_with_timeout(0).unwrap();
    // Processing really consumed/cached the SAME original, but a primary
    // own-GS reflection is observational, never a second durable writer.
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
        .unwrap()
        .unwrap();
    assert_eq!(cached.packet_id(), prepared.packet.packet_id());
    assert_eq!(cached.timestamp(), prepared.packet.timestamp());
    assert_eq!(
        automatic_idle_test_snapshot(),
        baseline,
        "own-source callback leaves exact Store and bytes unchanged"
    );
    // queue_counters[2] is current depth, not a cumulative accepted count.
    let admitted = router.queue_counters()[2];
    commit_admitted_launch(&prepared)
        .expect("explicit admitted local publisher owns durable Launch CAS");
    let committed = automatic_idle_test_snapshot();
    let observed = store().lock().unwrap().values;
    assert_eq!(
        (observed.flight_state, observed.flight_state_stamp),
        (7, prepared.packet.timestamp())
    );
    commit_admitted_launch(&prepared).expect("SECOND identical admitted commit is idempotent");
    assert_eq!(
        automatic_idle_test_snapshot(),
        committed,
        "duplicate local CAS never rewrites or changes revision"
    );
    assert_eq!(
        router.queue_counters()[2],
        admitted,
        "post-admission publication must never enqueue again"
    );
    {
        let mut store = store().lock().unwrap();
        let mut next = store.values;
        next.flight_state = 15;
        next.flight_state_stamp = prepared.packet.timestamp() + 1;
        store.commit(next).unwrap();
    }
    assert!(commit_admitted_launch(&prepared).is_err());
    assert_eq!(flight_state(), 15);
}
#[test]
fn board_abort_retained_sdk_refresh_never_becomes_a_gs_owned_abort() {
    const NAME: &str = "network_variables::persistence_callback_tests::board_abort_retained_sdk_refresh_never_becomes_a_gs_owned_abort";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let source = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    initialize_for_role(&source, false).unwrap();
    let desired = flight_state();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let packet = Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "AB",
        9000,
        Arc::from([15u8]),
    )
    .unwrap();
    let original_id = packet.packet_id();
    source.rx(&packet).unwrap();
    assert_eq!(flight_state(), desired);
    let peer = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("RF"),
    ));
    peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let capture = received.clone();
    peer.on_network_variable_update(ty, move |p| {
        capture.lock().unwrap().push(p.clone());
        Ok(())
    })
    .unwrap();
    let received_peer = peer.clone();
    source.add_side_packet("to-rf", move |p| received_peer.rx_from_side(p, 0));
    let received_source = source.clone();
    peer.add_side_packet("to-gs", move |p| received_source.rx_from_side(p, 0));
    for _ in 0..4 {
        source.process_all_queues_with_timeout(0).unwrap();
        peer.process_all_queues_with_timeout(0).unwrap();
    }
    peer.invalidate_network_variable_cache(ty);
    received.lock().unwrap().clear();
    assert!(peer.get_network_variable(ty, None).unwrap().is_none());
    for _ in 0..4 {
        peer.process_all_queues_with_timeout(0).unwrap();
        source.process_all_queues_with_timeout(0).unwrap();
    }
    // The station answers FLIGHT_STATE requests only with its own write,
    // never with a board's report it cached (it has written none here).
    let refreshed = peer.get_cached_network_variable(ty).unwrap();
    assert!(
        refreshed
            .as_ref()
            .is_none_or(|p| p.packet_id() != original_id && p.sender() == "GS"),
        "the board's retained report is never served back: {refreshed:?}"
    );
    assert!(
        received
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.packet_id() != original_id)
    );
    assert_eq!(flight_state(), desired);
    let own = flight_state_packet(store().lock().unwrap().values).unwrap();
    assert_eq!(own.sender(), "GS");
    assert_eq!(own.payload(), &[desired]);
    assert_ne!(own.payload(), &[15]);
}

#[test]
fn first_unchanged_sdk_state_still_creates_a_missing_durable_cache() {
    const NAME: &str = "network_variables::persistence_callback_tests::first_unchanged_sdk_state_still_creates_a_missing_durable_cache";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("RRLS"));
    initialize_for_role(&router, true).unwrap();
    let path = store().lock().unwrap().path.clone();
    assert!(!path.exists());
    let current = flight_state();
    assert!(!store().lock().unwrap().durable);
    router
        .rx(&packet(FLIGHT_STATE_TYPE, "FLIGHT_STATE", current).unwrap())
        .unwrap();
    assert!(path.exists());
    assert_eq!(load(&path).flight_state, current);
    assert!(store().lock().unwrap().durable);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn equal_durable_local_commands_still_publish_distinct_fresh_packets() {
    const NAME: &str = "network_variables::persistence_callback_tests::equal_durable_local_commands_still_publish_distinct_fresh_packets";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    crate::telemetry_task::refresh_host_network_time(&router, get_current_timestamp_ms());
    initialize_for_role(&router, false).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let output = sent.clone();
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    router.add_side_packet("owner", move |packet| {
        if packet.data_type() == ty {
            output.lock().unwrap().push(packet.clone());
        }
        Ok(())
    });
    router.clear_queues();
    sent.lock().unwrap().clear();
    set_flight_state(&router, 1).unwrap();
    set_flight_state(&router, 1).unwrap();
    let packets = sent.lock().unwrap();
    assert_eq!(
        packets.len(),
        2,
        "disk suppression must never coalesce network commands"
    );
    assert_ne!(packets[0].packet_id(), packets[1].packet_id());
    assert_eq!(packets[0].payload(), &[1]);
    assert_eq!(packets[1].payload(), &[1]);
    assert!(packets[1].timestamp() >= packets[0].timestamp());
}

#[test]
fn retained_flight_state_keeps_origin_through_disk_reload_and_sdk_seed() {
    crate::telemetry_schema::initialize().unwrap();
    let path =
        std::env::temp_dir().join(format!("gs-state-origin-{}.json", rand::random::<u128>()));
    let values = PersistentVariables {
        flight_state: 15,
        flight_state_stamp: 1000,
        ..Default::default()
    };
    persist(&path, values).unwrap();
    let restored = VariableStore::new(path.clone());
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    crate::telemetry_task::refresh_host_network_time(&router, get_current_timestamp_ms());
    let retained = flight_state_packet(restored.values).unwrap();
    assert_eq!(retained.timestamp(), 1000);
    assert_eq!(retained.payload(), &[15]);
    router
        .enable_network_variable(
            crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE),
            NetworkVariablePermissions::READ_WRITE,
        )
        .unwrap();
    router.seed_managed_variable(retained).unwrap();
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
        .unwrap()
        .unwrap();
    assert_eq!(
        cached.timestamp(),
        1000,
        "reseed must remain older than a later recovery cutoff"
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn legacy_flight_state_origin_is_unknown_instead_of_freshened() {
    crate::telemetry_schema::initialize().unwrap();
    let values: PersistentVariables = serde_json::from_str(r#"{"flight_state":15}"#).unwrap();
    assert_eq!(flight_state_packet(values).unwrap().timestamp(), 0);
}

#[test]
fn actual_primary_bootstrap_preserves_recorded_state_origin() {
    const NAME: &str = "network_variables::persistence_callback_tests::actual_primary_bootstrap_preserves_recorded_state_origin";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let values = serde_json::from_str(r#"{"flight_state":15,"flight_state_stamp":1000}"#).unwrap();
    persist(&cache_path(), values).unwrap();
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    initialize_for_role(&router, false).unwrap();
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE))
        .unwrap()
        .unwrap();
    assert_eq!(cached.payload(), &[15]);
    assert_eq!(
        cached.timestamp(),
        1000,
        "boot must not mint fresh time for a retained Abort"
    );
}

#[test]
fn unsynchronized_state_change_does_not_modify_retained_state() {
    const NAME: &str = "network_variables::persistence_callback_tests::unsynchronized_state_change_does_not_modify_retained_state";
    if !isolated(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    let before = store().lock().unwrap().values;
    assert!(set_flight_state(&router, 15).is_err());
    assert_eq!(store().lock().unwrap().values, before);
}

#[test]
fn failed_store_commit_is_atomic_for_every_cached_field_and_retries() {
    let path = std::env::temp_dir()
        .join(format!(
            "variable-atomic-{}-{}",
            std::process::id(),
            rand::random::<u128>()
        ))
        .join("cache.json");
    let original = PersistentVariables {
        av_bay_underglow: true,
        flight_buzzer: true,
        flight_state: 4,
        flight_state_stamp: 100,
        flight_state_epoch: 0,
        daq_log_clock: [7, 123456],
        daq_log_clock_stamp: 0,
        daq_log_last_session: 7,
    };
    persist(&path, original).unwrap();
    let mut state = VariableStore::new(path.clone());
    assert!(state.durable);
    let replacement = PersistentVariables {
        av_bay_underglow: false,
        flight_buzzer: false,
        flight_state: 5,
        flight_state_stamp: 200,
        flight_state_epoch: 0,
        daq_log_clock: [8, 123789],
        daq_log_clock_stamp: 0,
        daq_log_last_session: 8,
    };
    let temporary = path.with_extension("json.tmp");
    fs::create_dir(&temporary).unwrap();
    assert!(state.commit(replacement).is_err());
    assert_eq!(state.values, original);
    assert!(state.durable);
    assert_eq!(load(&path), original);
    fs::remove_dir(&temporary).unwrap();
    state.commit(replacement).unwrap();
    assert_eq!(state.values, replacement);
    assert_eq!(load(&path), replacement);
    // Also fail after a successful temporary-file write, at rename itself.
    let saved = path.with_extension("saved");
    fs::rename(&path, &saved).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(state.commit(original).is_err());
    assert_eq!(state.values, replacement);
    assert_eq!(load(&saved), replacement);
    fs::remove_dir(&path).unwrap();
    fs::rename(&saved, &path).unwrap();
    state.commit(original).unwrap();
    assert_eq!(state.values, original);
    assert_eq!(load(&path), original);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
