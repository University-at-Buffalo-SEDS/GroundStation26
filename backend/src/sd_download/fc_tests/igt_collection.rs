// IGT dataset collection and matching.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn igt_landing_collects_and_attaches_with_the_dataset_provenance() {
    let root = TestDirectory::new();
    let folder = capture(&root.0, EventKind::GroundTest).await;
    let (launch, _, files) = flight_files();
    let imu: &[u8] = b"t_ms,ax_mps2,ay_mps2,az_mps2,gx_dps,gy_dps,gz_dps\n0,0,0,9.8,0,0,0\n";
    let baro: &[u8] = b"t_ms,alt_m,pressure_pa,temp_c\n0,0,101000,20\n";
    let dataset = [("IMU0.CSV", imu), ("BARO0.CSV", baro)];
    // A committed set with the same files (another one differs).
    let sets = root.0.join("igt-sets");
    for (set, files) in [("nominal_10k", &dataset[..]), ("high_wind", &dataset[..1])] {
        std::fs::create_dir_all(sets.join(set).join("IGT")).unwrap();
        for (name, bytes) in files {
            std::fs::write(sets.join(set).join("IGT").join(name), bytes).unwrap();
        }
    }
    let (gs, fc) = link();
    serve(&fc, Arc::new(igt_card(files, &dataset)));
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut env, fakes) = env(manager, gs.clone(), &root.0, 10_000_000, false);
    env.igt = true;
    env.igt_sets = sets;
    env.service = Arc::new(|| Some(true));
    // The simulated flight lands; Landed held 5 s starts the collection.
    observe_at(&root.0, FlightState::InFlight, 1_000);
    observe_at(&root.0, FlightState::Landed, 10_000);
    assert!(evaluate_at(&root.0, true, Some(T0), Link::Radio, 14_999).is_none());
    let job = evaluate_at(&root.0, true, Some(T0), Link::Radio, 15_000)
        .expect("IGT landing starts the collection");
    assert_eq!(job.trigger, "landed_confirmed");
    tokio::time::timeout(Duration::from_secs(60), run(env))
        .await
        .unwrap();
    let job = load(&root.0).jobs.pop().unwrap();
    assert_eq!(
        (job.done, job.phase.as_str()),
        (true, "complete"),
        "{job:?}"
    );
    let recorded = job.igt_dataset.clone().expect("dataset recorded");
    assert_eq!(recorded.matched.as_deref(), Some("nominal_10k"));
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    assert_eq!(manifest.event_type, EventKind::GroundTest);
    let entry = manifest.board_sd.iter().find(|e| e.board == "FC").unwrap();
    assert_eq!(
        (entry.source.as_str(), entry.link.as_deref(), entry.bytes),
        ("network_download", Some("radio"), launch.len() as u64)
    );
    assert_eq!(
        std::fs::read(folder.join("board_sd/FC").join(launch_name())).unwrap(),
        launch
    );
    let provenance = entry.igt_dataset.as_ref().expect("IGT dataset provenance");
    assert_eq!(provenance, &recorded);
    let names: Vec<&str> = provenance.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["IMU0.CSV", "BARO0.CSV"]);
    for (file, (_, bytes)) in provenance.files.iter().zip(dataset) {
        assert_eq!(file.size, bytes.len() as u64);
        let sha: String = ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(file.sha256, sha);
    }
    // Nothing but the launch file was downloaded.
    assert!(!root.0.join("sd-downloads/FC/IGT").exists());
    let notes = fakes.notes.lock().unwrap().join("\n");
    assert!(notes.contains("attached to the Integrated ground test capture (IGT dataset nominal_10k (IMU0.CSV, BARO0.CSV))"), "{notes}");
    assert!(!notes.contains("not available"), "{notes}");
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn igt_collection_against_an_image_without_the_igt_directory_attaches_without_a_dataset() {
    let root = TestDirectory::new();
    let folder = capture(&root.0, EventKind::GroundTest).await;
    let (_, _, files) = flight_files();
    let (gs, fc) = link();
    // The mock answers an unknown directory with END: an empty dataset.
    serve(&fc, Arc::new(mock_fc(files)));
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut env, _) = env(manager, gs.clone(), &root.0, 10_000_000, false);
    env.igt = true;
    new_job(&root.0);
    tokio::time::timeout(Duration::from_secs(60), run(env))
        .await
        .unwrap();
    let job = load(&root.0).jobs.pop().unwrap();
    assert_eq!(
        (job.done, job.phase.as_str()),
        (true, "complete"),
        "{job:?}"
    );
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    let entry = manifest.board_sd.iter().find(|e| e.board == "FC").unwrap();
    let provenance = entry.igt_dataset.as_ref().unwrap();
    assert!(provenance.files.is_empty() && provenance.matched.is_none());
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[test]
fn igt_dataset_names_and_matching() {
    for ok in ["IMU0.CSV", "baro9.csv", "GPS3.CSV"] {
        assert!(igt_dataset_name(ok), "{ok}");
    }
    for bad in [
        "IMU10.CSV",
        "IMU.CSV",
        "IMUA.CSV",
        "IMU0.TXT",
        "XIMU0.CSV",
        "irec-1-000.csv",
    ] {
        assert!(!igt_dataset_name(bad), "{bad}");
    }
    let root = TestDirectory::new();
    std::fs::create_dir_all(root.0.join("set/IGT")).unwrap();
    std::fs::write(root.0.join("set/IGT/IMU0.CSV"), b"a").unwrap();
    std::fs::write(root.0.join("set/README.md"), b"x").unwrap();
    let sha = board_sd::sha256_hex(&root.0.join("set/IGT/IMU0.CSV")).unwrap();
    let file = |name: &str, sha: &str| IgtDatasetFile {
        name: name.into(),
        size: 1,
        sha256: sha.into(),
    };
    assert_eq!(
        match_igt_dataset(&[file("imu0.csv", &sha)], &root.0).as_deref(),
        Some("set"),
        "names are case-insensitive"
    );
    assert!(
        match_igt_dataset(&[file("IMU0.CSV", "00")], &root.0).is_none(),
        "content differs"
    );
    assert!(
        match_igt_dataset(&[file("IMU0.CSV", &sha), file("BARO0.CSV", &sha)], &root.0).is_none(),
        "extra file"
    );
    assert!(match_igt_dataset(&[], &root.0).is_none());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rrls_keeps_verified_files_in_its_outbox_and_reports_power_off_ready() {
    let root = TestDirectory::new();
    capture(&root.0, EventKind::Launch).await;
    let (launch, _, files) = flight_files();
    let (gs, fc) = link();
    serve(&fc, Arc::new(mock_fc(files)));
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut env, fakes) = env(manager, gs.clone(), &root.0, 10_000_000, true);
    env.outbox = true;
    let job = new_job(&root.0);
    tokio::time::timeout(Duration::from_secs(60), run(env))
        .await
        .unwrap();
    let outbox = relay::load_outbox(&root.0);
    assert_eq!(outbox.len(), 2, "{outbox:?}");
    let entry = outbox.iter().find(|e| e.kind == "launch").unwrap();
    assert_eq!(
        (entry.bytes, entry.lead_up_resolved),
        (launch.len() as u64, true)
    );
    assert_eq!(
        entry.sha256,
        board_sd::sha256_hex(&root.0.join("sd-downloads/FC/outbox").join(launch_name())).unwrap()
    );
    assert!(
        outbox
            .iter()
            .any(|e| e.kind == "lead_up" && e.name.ends_with(".leadup.csv"))
    );
    assert!(
        fakes
            .notes
            .lock()
            .unwrap()
            .iter()
            .any(|n| n.contains("received by the RRLS, checksums verified"))
    );
    // Seen from the GS through the relay listing: ready before any forward.
    let relay_view = relay::RelayState {
        rrls_outbox: outbox,
        ..Default::default()
    };
    let pending = FcJob {
        triggered_at_ms: job.triggered_at_ms.min(now_ms() - 60_000),
        ..FcJob::default()
    };
    let power = relay::power_off_for(Some(&pending), true, &relay_view);
    assert_eq!((power.ready, power.at.as_deref()), (true, Some("RRLS")));
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test]
async fn attachment_follows_ground_test_and_hitl_captures_too() {
    for kind in [EventKind::GroundTest, EventKind::Hitl, EventKind::Launch] {
        let root = TestDirectory::new();
        let folder = capture(&root.0, kind).await;
        let path = root.0.join("sd-downloads/FC/ROOT").join(launch_name());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, fc_csv(T0 - 10_000, T0 + 20_000, 100)).unwrap();
        let provenance = board_sd::Provenance {
            source: "network_download".into(),
            link: Some("wired".into()),
            relay: None,
            igt_dataset: None,
        };
        let outcome =
            board_sd::offer_file_with(&root.0, &path, &launch_name(), &provenance).unwrap();
        assert_eq!(
            outcome,
            vec![board_sd::Outcome::Attached(folder.clone())],
            "{kind:?}"
        );
        let manifest = crate::recording_store::read_manifest(&folder).unwrap();
        assert_eq!(
            manifest.board_sd[0].link.as_deref(),
            Some("wired"),
            "{kind:?}"
        );
        assert_eq!(
            manifest.board_sd[0].sd_format.as_ref().unwrap().schema,
            "deadbeef"
        );
    }
    // A headerless (older) file still attaches, without a format.
    let root = TestDirectory::new();
    let folder = capture(&root.0, EventKind::Launch).await;
    let path = root.0.join("old").join(launch_name());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = String::from_utf8(fc_csv(T0, T0 + 1000, 100))
        .unwrap()
        .replace(FORMAT_LINE, "");
    std::fs::write(&path, old).unwrap();
    board_sd::offer_file(&root.0, &path, &launch_name(), "sd_import").unwrap();
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    assert!(manifest.board_sd[0].sd_format.is_none() && manifest.board_sd[0].link.is_none());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pauses_for_commands_gps_and_operator_stop_then_resumes() {
    let root = TestDirectory::new();
    capture(&root.0, EventKind::Launch).await;
    let launch = fc_csv(T0 - 10_000, T0 + 50_000, 100);
    let (gs, fc) = link();
    let board = Arc::new(mock_fc(vec![(launch_name(), launch.clone(), false)]));
    serve(&fc, board.clone());
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    // 600 B/s of DATA: several seconds for the file, time to pause it in the middle.
    let (env, fakes) = env(manager, gs.clone(), &root.0, 600, false);
    let job = new_job(&root.0);
    let worker = tokio::spawn(run(env));
    let part = root
        .0
        .join("sd-downloads/FC/ROOT")
        .join(format!("{}.part", launch_name()));
    let size = || std::fs::metadata(&part).map_or(0, |m| m.len());
    assert!(wait_for(Duration::from_secs(10), || size() >= 2048).await);
    let paused_with = |reason: &'static str| {
        let root = root.0.clone();
        move || {
            load(&root).jobs.iter().any(|j| {
                j.paused_reason
                    .as_deref()
                    .is_some_and(|r| r.contains(reason))
            })
        }
    };
    // Command traffic: paused for the quiet time, then resumes by itself.
    fakes.signals.note_command(now_ms());
    assert!(wait_for(Duration::from_secs(2), paused_with("commands")).await);
    let frozen = size();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(size(), frozen, "no reads during the command quiet time");
    assert!(
        wait_for(Duration::from_secs(5), || size() > frozen).await,
        "resumed after the quiet time"
    );
    // Recovery GPS was arriving and stalls: paused until it is back.
    for i in 0..3 {
        fakes.signals.note_gps(now_ms() - 3_000 + i * 500);
    }
    assert!(wait_for(Duration::from_secs(3), paused_with("GPS")).await);
    let frozen = size();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(size(), frozen);
    fakes.signals.note_gps(now_ms());
    assert!(
        wait_for(Duration::from_secs(5), || size() > frozen).await,
        "resumed when GPS returned"
    );
    // Operator stop: persisted, holds until resumed.
    set_stopped(&root.0, true, Some("operator".into()));
    assert!(wait_for(Duration::from_secs(3), paused_with("operator")).await);
    let frozen = size();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(), frozen);
    assert!(load(&root.0).stopped, "the stop is persisted");
    assert!(
        !launch_file_owed(&root.0),
        "a stopped collection does not hold the DAQ lead-up"
    );
    // Any other block (e.g. congestion) also holds.
    *fakes.blocked.lock().unwrap() = Some("radio link congested".into());
    set_stopped(&root.0, false, None);
    assert!(wait_for(Duration::from_secs(3), paused_with("congested")).await);
    *fakes.blocked.lock().unwrap() = None;
    // GPS keeps arriving while the rest of the file streams.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !load(&root.0).jobs[0].done && Instant::now() < deadline {
        fakes.signals.note_gps(now_ms());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let done = wait_done(&root.0, Duration::from_secs(1)).await;
    assert!(done.done, "{done:?}");
    assert_eq!(done.id, job.id);
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_drop_and_a_restart_resume_from_the_persisted_offset() {
    let root = TestDirectory::new();
    capture(&root.0, EventKind::Hitl).await;
    let launch = fc_csv(T0 - 10_000, T0 + 60_000, 100);
    let (gs, fc) = link();
    let link_up = Arc::new(AtomicBool::new(true));
    let drop_link = link_up.clone();
    let board = Arc::new(mock_fc(vec![(launch_name(), launch.clone(), false)]));
    board.trigger(20 * 1024, move || drop_link.store(false, Ordering::SeqCst));
    serve(&fc, board.clone());
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut first, _) = env(manager, gs.clone(), &root.0, 1_500, false);
    let up = link_up.clone();
    let inner = first.pause.clone();
    first.pause = Arc::new(move |stage| {
        (!up.load(Ordering::SeqCst))
            .then(|| "FC unreachable".to_string())
            .or_else(|| inner(stage))
    });
    new_job(&root.0);
    let worker = tokio::spawn(run(first));
    let part = root
        .0
        .join("sd-downloads/FC/ROOT")
        .join(format!("{}.part", launch_name()));
    assert!(
        wait_for(Duration::from_secs(10), || load(&root.0).jobs[0]
            .paused_reason
            .as_deref()
            == Some("FC unreachable"))
        .await
    );
    let kept = std::fs::metadata(&part).unwrap().len();
    assert!(kept > 0 && kept < launch.len() as u64, "kept {kept}");
    // The station restarts: the worker is gone, a new one (fresh manager)
    // picks the persisted job up and resumes after the kept bytes.
    worker.abort();
    let _ = worker.await;
    assert!(!worker_running(&root.0));
    let served_before = board.served.load(Ordering::SeqCst);
    link_up.store(true, Ordering::SeqCst);
    let manager2: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (second, _) = env(manager2, gs.clone(), &root.0, 10_000_000, false);
    tokio::time::timeout(Duration::from_secs(30), run(second))
        .await
        .unwrap();
    let job = load(&root.0).jobs.pop().unwrap();
    assert!(job.done, "{job:?}");
    let resumed = manager2.list().into_iter().next().unwrap();
    assert_eq!(
        resumed.resumed_from, kept,
        "resumed from the persisted offset"
    );
    let served_after = board.served.load(Ordering::SeqCst) - served_before;
    assert_eq!(
        served_after,
        launch.len() as u64 - kept + 512,
        "only the rest, plus the 512-byte resume check"
    );
    assert!(job.capture.as_deref().unwrap().contains("hitl"), "{job:?}");
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_fc_image_reporting_no_service_ends_with_a_clear_status() {
    let root = TestDirectory::new();
    // The FC answers discovery but serves nothing on port 4511, and its
    // BOARD_HEALTH says so (word 6 bit 29 clear). IGT mode or not.
    let (gs, fc) = link();
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut env, fakes) = env(manager, gs.clone(), &root.0, 10_000_000, false);
    env.igt = true;
    env.service = Arc::new(|| Some(false));
    new_job(&root.0);
    let finished = tokio::time::timeout(Duration::from_secs(60), run(env)).await;
    let job = load(&root.0).jobs.pop().unwrap();
    assert!(finished.is_ok(), "{job:?}");
    assert_eq!(
        (job.done, job.phase.as_str()),
        (true, "unavailable"),
        "{job:?}"
    );
    assert!(
        job.message
            .contains("FC SD service not available in this FC image"),
        "{job:?}"
    );
    assert_eq!(fakes.notes.lock().unwrap().len(), 1, "one clear notice");
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn igt_no_longer_gives_up_on_an_fc_that_reports_the_service() {
    let root = TestDirectory::new();
    // Silent on 4511 for now, but the ground-test image reports the service
    // (or no fresh report yet): well past the 2 s no-service bound the job is
    // still listing or retrying, as in flight; no "not available" notice.
    let (gs, fc) = link();
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    for service in [Some(true), None] {
        let root = TestDirectory::new();
        let (mut env, fakes) = env(manager, gs.clone(), &root.0, 10_000_000, false);
        env.igt = true;
        env.service = Arc::new(move || service);
        new_job(&root.0);
        let _ = tokio::time::timeout(Duration::from_secs(6), run(env)).await;
        let job = load(&root.0).jobs.pop().unwrap();
        assert!(
            !job.done && job.phase != "unavailable",
            "{service:?}: {job:?}"
        );
        assert!(
            fakes
                .notes
                .lock()
                .unwrap()
                .iter()
                .all(|n| !n.contains("not available")),
            "{service:?}"
        );
    }
    drop(root);
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_to_the_rrls_path_and_back_resumes_the_direct_copy_from_its_offset() {
    use crate::sd_download::relay::{Path as Route, PathMetrics, choose_path};
    let root = TestDirectory::new();
    capture(&root.0, EventKind::Launch).await;
    let launch = fc_csv(T0 - 10_000, T0 + 50_000, 100);
    let (gs, fc) = link();
    let board = Arc::new(mock_fc(vec![(launch_name(), launch.clone(), false)]));
    serve(&fc, board.clone());
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (mut env, _) = env(manager, gs.clone(), &root.0, 1_500, false);
    let good = PathMetrics {
        gs_direct_age_ms: Some(100),
        gs_good: 500,
        rrls_online: true,
        rrls_hears_av_bay: true,
        rrls_good: 500,
        rrls_can_transmit: true,
        ..Default::default()
    };
    let metrics = Arc::new(Mutex::new(good));
    let m = metrics.clone();
    env.pause = Arc::new(move |_| match choose_path(&m.lock().unwrap()) {
        (Route::Rrls, why) => Some(format!("collected through the RRLS: {why}")),
        (Route::Direct, _) => None,
    });
    new_job(&root.0);
    let worker = tokio::spawn(run(env));
    let part = root
        .0
        .join("sd-downloads/FC/ROOT")
        .join(format!("{}.part", launch_name()));
    let size = || std::fs::metadata(&part).map_or(0, |m| m.len());
    assert!(wait_for(Duration::from_secs(10), || size() >= 4096).await);
    // The direct link degrades while the RRLS hears the AV bay cleanly.
    metrics.lock().unwrap().gs_direct_age_ms = Some(10_000);
    assert!(
        wait_for(Duration::from_secs(3), || load(&root.0).jobs[0]
            .paused_reason
            .as_deref()
            .is_some_and(|r| r.contains("RRLS")))
        .await
    );
    let kept = size();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(size(), kept, "the direct fetch yields to the RRLS path");
    // Direct is good again: the direct copy continues from its offset.
    metrics.lock().unwrap().gs_direct_age_ms = Some(100);
    let done = wait_done(&root.0, Duration::from_secs(20)).await;
    assert!(done.done, "{done:?}");
    // Held open (rate 0) or reopened: either way never from zero.
    let resumed = manager
        .list()
        .into_iter()
        .map(|j| j.resumed_from)
        .max()
        .unwrap();
    assert!(resumed == 0 || resumed == kept, "resumed from {resumed}");
    let served = board.served.load(Ordering::SeqCst);
    assert!(
        served < launch.len() as u64 + 32 * 1024,
        "the copy continued from its offset ({served} B read)"
    );
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
