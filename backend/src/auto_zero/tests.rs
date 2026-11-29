use super::*;
fn config() -> loadcell::LoadcellCalibrationFile {
    let mut cfg = loadcell::LoadcellCalibrationFile::default();
    cfg.ch1.m = Some(1.0);
    cfg.ch1.b = Some(0.0);
    cfg.ch1_zero_raw = None;
    cfg
}
#[test]
fn replayed_network_owner_does_not_renew_quality_or_freshness() {
    let mut runtime = Runtime::default();
    runtime.observe_packet("KG1000", 0.2, 0);
    let original = runtime.kg1000[0].at;
    runtime.observe_packet("KG1000", 0.7, 0);
    assert_eq!(runtime.kg1000.len(), 1);
    assert_eq!(runtime.kg1000[0].raw, 0.2);
    assert_eq!(
        runtime.kg1000[0].at.duration_since(original),
        Duration::ZERO
    );
    // One logical packet may legitimately contain independent channels.
    runtime.observe_packet("KG50", 0.3, 0);
    assert_eq!(runtime.kg50.len(), 1);
}

#[tokio::test]
async fn computed_zero_from_previous_reset_generation_cannot_save_or_start_fill() {
    let state = crate::state::tests::test_app_state().await;
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../auto_zero/fixtures/incident-2026-10-31-kg1000.json"
    ))
    .unwrap();
    let cfg: loadcell::LoadcellCalibrationFile =
        serde_json::from_value(fixture["calibration"].clone()).unwrap();
    let samples: Vec<f32> = fixture["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["raw"].as_f64().unwrap() as f32)
        .collect();
    let (computed_raw, _) = stable(&samples, &cfg, "KG1000").unwrap();
    *state.loadcell_calibration.lock().unwrap() = cfg.clone();
    let token = {
        let mut runtime = state.auto_zero.lock().unwrap();
        *runtime = Runtime::testing(true);
        runtime.pending = true;
        runtime.observe("KG50", 0.1);
        runtime.observe("KG1000", 0.2);
        runtime.generation
    };
    let calibration_file = loadcell::calibration_file_for_test();
    let before_disk = std::fs::read(&calibration_file).ok();
    let armed = crate::gse::automatic_generation(&state);
    // The result has ALREADY passed the real 200-sample quality check.
    // Hold its actual commit on another thread while the real staged reset
    // helper wins DISPATCH -> zeroRuntime and invalidates the epoch/token.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let late_state = state.clone();
    let late_cfg = cfg.clone();
    let late = std::thread::spawn(move || {
        ready_tx.send(()).unwrap();
        resume_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        commit_tare(&late_state, &late_cfg, "KG1000", token, armed, computed_raw)
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let next = crate::gse::reset_generation::invalidate_capture_epoch(&state, armed).unwrap();
    assert_eq!(next, armed + 1);
    {
        let runtime = state.auto_zero.lock().unwrap();
        assert!(!runtime.pending && runtime.kg50.is_empty() && runtime.kg1000.is_empty());
    }
    resume_tx.send(()).unwrap();
    assert!(late.join().unwrap().is_err());
    let token_after_reset = state.auto_zero.lock().unwrap().generation;
    assert!(
        commit_tare(
            &state,
            &cfg,
            "KG1000",
            token_after_reset,
            armed,
            computed_raw
        )
        .is_err(),
        "the global arm guard must reject even a matching local token"
    );
    assert!(
        commit_tare(&state, &cfg, "KG1000", token, next, computed_raw).is_err(),
        "the local arm guard must reject even a matching global epoch"
    );
    assert_eq!(
        serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap(),
        serde_json::to_value(&cfg).unwrap()
    );
    assert_eq!(std::fs::read(&calibration_file).ok(), before_disk);
    *state.latest_fill_mass_kg.lock().unwrap() = Some(42.0);
    crate::gse::start_fill_after_automatic_zero(&state, armed);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), Some(42.0));
    assert!(!crate::gse::active(&state));
    // The current epoch also cannot commit while a real retained Stop owns safety.
    state.manual_abort_intent.request();
    assert!(
        commit_tare(
            &state,
            &cfg,
            "KG1000",
            token,
            crate::gse::automatic_generation(&state),
            computed_raw
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&calibration_file).ok(), before_disk);
}

#[test]
fn zero_band_ignores_isolated_outliers() {
    let mut raw = vec![0.2; COUNT];
    raw[0] = 900.;
    raw[1] = -900.;
    let (mean, zero) = stable(&raw, &config(), "KG1000").unwrap();
    assert!(zero);
    assert!((mean - 0.2).abs() < 0.001);
}
#[test]
fn an_over_range_sample_blocks_the_zero_with_a_reason() {
    let mut raw = vec![0.2; COUNT];
    raw[7] = f32::INFINITY;
    raw[8] = f32::NEG_INFINITY;
    let err = stable(&raw, &config(), "KG1000").unwrap_err();
    assert_eq!(
        err,
        "KG1000 was over range during the automatic-zero window (2 samples); no automatic zero was applied — bring the input back in range"
    );
    // The marker is kept in the window (not dropped as missing data).
    let mut rt = Runtime::default();
    rt.observe("KG1000", f32::INFINITY);
    rt.observe("KG1000", f32::NAN);
    rt.observe("KG1000", 0.2);
    assert_eq!(rt.captured_source_counts_for_test(), [0, 2]);
}
#[test]
fn movement_load_and_missing_samples_are_rejected() {
    assert!(stable(&vec![2.; COUNT], &config(), "KG1000").is_err());
    assert!(stable(&vec![0.; COUNT - 1], &config(), "KG1000").is_err());
    let raw: Vec<_> = (0..COUNT)
        .map(|i| if i % 2 == 0 { -0.7 } else { 0.7 })
        .collect();
    assert!(stable(&raw, &config(), "KG1000").is_err());
}
#[test]
fn history_is_bounded_and_capture_excludes_old_samples() {
    let mut rt = Runtime::default();
    for _ in 0..500 {
        rt.observe("KG1000", 0.0);
    }
    assert_eq!(rt.kg1000.len(), COUNT);
    // Consecutive Instant::now() calls can share a clock tick. Use an
    // explicit cutoff so this test does not depend on host clock precision.
    let latest = rt.kg1000.back().unwrap().at;
    assert!(!rt.samples("KG1000", latest).is_empty());
    assert!(
        rt.samples("KG1000", latest.later(Duration::from_nanos(1)))
            .is_empty()
    );
    rt.pending = true;
    let old = rt.generation;
    rt.cancel();
    assert!(!rt.pending);
    assert_ne!(old, rt.generation);
}
#[test]
fn manual_actions_cancel_a_pending_fill_but_duplicate_start_does_not() {
    let mut rt = Runtime::testing(true);
    rt.pending = true;
    rt.fill_pending = true;
    rt.cancel_for_command(&TelemetryCommand::StartFill);
    assert!(rt.pending);
    rt.cancel_for_command(&TelemetryCommand::Dump);
    assert!(!rt.pending);
    rt.pending = true;
    rt.fill_pending = false;
    rt.cancel_for_command(&TelemetryCommand::Abort);
    assert!(!rt.pending);
}
/// DAQ-Board's live streams: KG1000 at 50 Hz, the selected KG50 at
/// 20 Hz (daq_rates.h). Each zero's samples arrive in five seconds and
/// the two-second delivery margin is kept; the KG50's former 200
/// samples needed ten seconds and never fit.
#[test]
fn every_stream_fills_its_zero_capture_inside_the_window() {
    assert_eq!(WINDOW, Duration::from_secs(7));
    for (sensor, hz) in [("KG1000", 50u64), ("KG50", 20u64)] {
        let need_ms = sample_count(sensor) as u64 * 1_000 / hz;
        assert!(need_ms <= CAPTURE_MS, "{sensor}: {need_ms} ms");
        assert!(need_ms + TRANSPORT_MARGIN_MS <= WINDOW.as_millis() as u64);
        assert!(
            sample_count(sensor) >= 100,
            "{sensor}: enough samples for the 5 % tails"
        );
    }
    // the KG50 judges exactly its own sample count
    let mut cfg = config();
    cfg.extra_channels.insert(
        "kg50".into(),
        loadcell::GenericCalibrationChannel {
            linear: cfg.ch1.clone(),
            ..Default::default()
        },
    );
    assert!(stable(&vec![0.3; KG50_COUNT], &cfg, "KG50").unwrap().1);
    assert!(stable(&vec![0.3; COUNT], &cfg, "KG50").is_err());
}
#[test]
fn zero_band_boundaries_and_sustained_outliers() {
    assert!(stable(&vec![0.8; COUNT], &config(), "KG1000").unwrap().1);
    assert!(stable(&vec![-0.8; COUNT], &config(), "KG1000").unwrap().1);
    let mut values = vec![0.0; COUNT];
    values[..20].fill(2.0);
    assert!(stable(&values, &config(), "KG1000").is_err());
    assert!(stable(&values, &config(), "KG50").is_err());
}

#[test]
fn toggle_is_written_to_disk_and_pending_capture_cannot_change_it() {
    let dir = std::env::temp_dir().join(format!(
        "seds-auto-zero-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("auto_zero.json");
    let mut rt = Runtime::testing(true);
    rt.configure_at(
        Settings {
            enabled: false,
            before_launch: false,
        },
        &path,
    )
    .unwrap();
    let loaded: Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(!loaded.enabled);
    rt.pending = true;
    assert!(
        rt.configure_at(
            Settings {
                enabled: true,
                before_launch: false
            },
            &path
        )
        .is_err()
    );
    let loaded: Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(!loaded.enabled);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}
struct ReleaseCommitSave(Option<std::sync::mpsc::Sender<()>>, usize);
impl Drop for ReleaseCommitSave {
    fn drop(&mut self) {
        let mut slot = COMMIT_SAVE_HOOK.lock().unwrap();
        if slot.as_ref().is_some_and(|(owner, _)| *owner == self.1) {
            slot.take();
        }
        drop(slot);
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
#[tokio::test]
async fn closed_commit_tare_does_not_change_actual_file_or_calibration() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "closed_commit_tare_does_not_change_actual_file_or_calibration",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let cfg = config();
    *state.loadcell_calibration.lock().unwrap() = cfg.clone();
    let token = state.auto_zero.lock().unwrap().generation;
    let armed = crate::gse::automatic_generation(&state);
    let path = loadcell::calibration_file_for_test();
    let before = std::fs::read(&path).ok();
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    let result = commit_tare(&state, &cfg, "KG1000", token, armed, 0.123);
    let after = std::fs::read(&path).ok();
    if let Some(bytes) = &before {
        std::fs::write(&path, bytes).unwrap();
    } else {
        let _ = std::fs::remove_file(&path);
    }
    assert!(
        result.is_err(),
        "closed worker must not start disk/RAM effects"
    );
    assert_eq!(before, after);
    assert_eq!(
        serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap(),
        serde_json::to_value(&cfg).unwrap()
    );
}
#[tokio::test]
async fn held_save_worker_claim_survives_awaiter_cancellation_and_blocks_drain() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "held_save_worker_claim_survives_awaiter_cancellation_and_blocks_drain",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let cfg = config();
    *state.loadcell_calibration.lock().unwrap() = cfg.clone();
    let token = state.auto_zero.lock().unwrap().generation;
    let armed = crate::gse::automatic_generation(&state);
    let path = loadcell::calibration_file_for_test();
    let before = std::fs::read(&path).ok();
    let (ready, reached) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let release = ReleaseCommitSave(Some(release), Arc::as_ptr(&state) as usize);
    *COMMIT_SAVE_HOOK.lock().unwrap() = Some((
        Arc::as_ptr(&state) as usize,
        Box::new(move || {
            let _ = ready.send(());
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }),
    ));
    let (finished, done) = tokio::sync::oneshot::channel();
    let worker_state = state.clone();
    let outer = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            let result = commit_tare(&worker_state, &cfg, "KG1000", token, armed, 0.123);
            let _ = finished.send(result);
        })
        .await
        .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(2), reached)
        .await
        .unwrap()
        .unwrap();
    outer.abort();
    let _ = outer.await;
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    let fence = crate::operator_queue::Token::capture(&state, 77);
    let inflight = state
        .operator_dispatch_inflight
        .load(std::sync::atomic::Ordering::Acquire);
    let drain_allowed = crate::gse::with_closed_operator_queue(&state, fence, || ()).is_some();
    let disk_while_paused = std::fs::read(&path).ok();
    state.manual_abort_intent.request();
    drop(release); // RAII releases on every assertion/early-return path too
    let outcome = tokio::time::timeout(Duration::from_secs(2), done)
        .await
        .unwrap()
        .unwrap();
    let after = std::fs::read(&path).ok();
    if let Some(bytes) = &before {
        std::fs::write(&path, bytes).unwrap();
    } else {
        let _ = std::fs::remove_file(&path);
    }
    outcome.unwrap();
    assert_eq!(
        inflight, 1,
        "claim must belong to real blocking save worker"
    );
    assert!(!drain_allowed, "cancelled awaiter is not worker quiescence");
    assert_eq!(disk_while_paused, before);
    assert_ne!(after, before, "actual save still completes under its lease");
    assert_eq!(
        state
            .operator_dispatch_inflight
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    assert!(crate::gse::with_closed_operator_queue(&state, fence, || ()).is_none());
}

#[tokio::test]
async fn late_capture_error_cannot_cancel_new_run_but_fresh_error_still_cancels() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "late_capture_error_cannot_cancel_new_run_but_fresh_error_still_cancels",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    state.set_local_flight_state(crate::types::FlightState::Idle);
    let old = crate::gse::automatic_generation(&state);
    state
        .automatic_generation
        .store(old + 1, std::sync::atomic::Ordering::Release);
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    cancel_after_capture_failure(&state, old);
    let after_old = state.gse.lock().unwrap().engine.status.phase;
    // Also exercise the unchanged fresh/current fault path even in oldRED.
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    cancel_after_capture_failure(&state, old + 1);
    let after_fresh = state.gse.lock().unwrap().engine.status.phase;
    assert_ne!(after_fresh, gse_sequence::Phase::Filling);
    assert_eq!(after_old, gse_sequence::Phase::Filling);
}
