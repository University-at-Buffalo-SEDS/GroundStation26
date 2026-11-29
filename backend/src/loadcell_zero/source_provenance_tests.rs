use super::*;

fn input(source: Option<i64>, network: i64, receipt: i64) -> SourceSample<'static> {
    SourceSample {
        sender: "DAQ",
        sensor: "KG1000",
        timestamp_ms: receipt,
        source_timestamp_ms: source,
        source_epoch: 0,
        received_network_ms: network,
        raw: 0.2,
        temperature: Some(20.),
    }
}
fn wait_samples(service: &Service, count: u64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while service.status().report.samples < count && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(service.status().report.samples, count);
}
fn finish(service: &Service, capture: &Status) -> Status {
    service.stop(&capture.session_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while service.status().running && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = service.status();
    assert!(!status.running);
    status
}
fn directory(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "gs-source-capture-{label}-{}-{}",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
    ))
}

#[test]
fn an_over_range_sample_is_never_averaged_and_refuses_the_capture() {
    let dir = directory("ovr");
    let service = Service::default();
    let capture = service.start_in_dir("KG1000", 60, dir.clone()).unwrap();
    let epoch = 1_793_000_000_000;
    service.observe_source(input(Some(epoch), epoch, 1000));
    for (i, marker) in [f32::INFINITY, f32::NEG_INFINITY].into_iter().enumerate() {
        let mut over = input(
            Some(epoch + 1 + i as i64),
            epoch + 1 + i as i64,
            1001 + i as i64,
        );
        over.raw = marker;
        service.observe_source(over);
    }
    service.observe_source(input(Some(epoch + 3), epoch + 3, 1003));
    wait_samples(&service, 2);
    let done = finish(&service, &capture);
    assert_eq!((done.over_range_samples, done.rejected_samples), (2, 2));
    assert_eq!(
        done.error.as_deref(),
        Some("KG1000 over range during the capture (2 samples); fix the input and repeat")
    );
    let mut cfg = LoadcellCalibrationFile::default();
    assert!(
        service
            .apply(&capture.session_id, &mut cfg, false, 0.0)
            .is_err()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn reordered_stale_unknown_and_invalid_inputs_do_not_replace_fresh_constant_observations() {
    let dir = directory("utc");
    let service = Service::default();
    let capture = service.start_in_dir("KG1000", 60, dir.clone()).unwrap();
    let epoch = 1_793_000_000_000;
    service.observe_source(input(Some(epoch), epoch, 1000));
    service.observe_source(input(Some(epoch), epoch + 1, 1001)); // repeated original
    service.observe_source(input(Some(epoch - 1), epoch + 2, 1002)); // reordered
    service.observe_source(input(Some(epoch + 1), epoch + 2002, 1003)); // 2001ms stale
    service.observe_source(input(Some(epoch + 101), epoch, 1004)); // 101ms future
    service.observe_source(input(None, epoch + 3, 1005));
    let mut invalid = input(Some(epoch + 100), epoch + 100, 1006);
    invalid.raw = f32::NAN;
    service.observe_source(invalid); // must not advance the source watermark
    let mut other = input(Some(epoch + 999), epoch + 999, 1007);
    other.sensor = "KG50";
    service.observe_source(other); // another channel must not advance it
    let mut foreign = input(Some(epoch + 999), epoch + 999, 1008);
    foreign.sender = "GB";
    service.observe_source(foreign);
    service.observe_source(input(Some(epoch + 1), epoch + 2001, 1009)); // 2000ms accepted
    service.observe_source(input(Some(epoch + 2), epoch + 2, 1010));
    service.observe_source(input(Some(epoch + 3), epoch - 97, 1011)); // 100ms future accepted
    wait_samples(&service, 4);
    let done = finish(&service, &capture);
    assert_eq!(done.rejected_samples, 6);
    assert_eq!(done.dropped_samples, 0);
    assert!(!done.report.noise_ready && !done.report.thermal_ready);
    let mut cfg = LoadcellCalibrationFile::default();
    let before = serde_json::to_value(&cfg).unwrap();
    assert!(
        service
            .apply(&capture.session_id, &mut cfg, false, 100.)
            .is_err()
    );
    assert_eq!(serde_json::to_value(&cfg).unwrap(), before);
    let csv = std::fs::read_to_string(&done.csv_path).unwrap();
    let receipts: Vec<_> = csv
        .lines()
        .skip(1)
        .map(|line| line.split(',').next().unwrap())
        .collect();
    assert_eq!(
        receipts,
        vec!["1000", "1009", "1010", "1011"],
        "CSV retains original receipt timestamps"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fresh_constant_samples_with_distinct_source_times_keep_noise_quality_and_saved_conversion() {
    let dir = directory("fresh");
    let service = Service::default();
    let capture = service.start_in_dir("KG1000", 60, dir.clone()).unwrap();
    let epoch = 1_793_000_000_000;
    for index in 0..1200 {
        let time = index * 100;
        service.observe_source(input(Some(epoch + time), epoch + time, 1000 + time));
    }
    wait_samples(&service, 1200);
    let done = finish(&service, &capture);
    assert_eq!((done.rejected_samples, done.dropped_samples), (0, 0));
    assert!(done.report.noise_ready && !done.report.thermal_ready);
    let mut cfg = LoadcellCalibrationFile::default();
    cfg.ch1.m = Some(100.);
    cfg.ch1.b = Some(2.);
    service
        .apply(&capture.session_id, &mut cfg, false, 100.)
        .unwrap();
    assert_eq!(cfg.ch1.m, Some(100.), "tare preserves the saved slope");
    assert!(
        crate::loadcell::calibrated_weight_kg(&cfg, "KG1000", 0.2)
            .unwrap()
            .abs()
            < 0.0001
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn uptime_clock_reset_requires_new_capture_and_channel_watermarks_remain_separate() {
    let dir = directory("uptime");
    let service = Service::default();
    let first = service.start_in_dir("KG1000", 60, dir.clone()).unwrap();
    let network = 1_793_000_000_000;
    service.observe_source(input(Some(100), network, 1000));
    service.observe_source(input(Some(101), network + 1, 1001));
    service.observe_source(input(Some(0), network + 2, 1002));
    service.observe_source(input(Some(101), network + 3, 1003));
    wait_samples(&service, 2);
    let done = finish(&service, &first);
    assert_eq!(done.rejected_samples, 2);
    let restarted = service.start_in_dir("KG1000", 60, dir.clone()).unwrap();
    service.observe_source(input(Some(0), network + 4, 1004));
    wait_samples(&service, 1);
    let done = finish(&service, &restarted);
    assert_eq!(done.rejected_samples, 0);
    let second = service.start_in_dir("KG50", 60, dir.clone()).unwrap();
    let mut selected = input(Some(0), network + 4, 1004);
    selected.sensor = "KG50";
    service.observe_source(selected);
    wait_samples(&service, 1);
    let done = finish(&service, &second);
    assert_eq!(done.rejected_samples, 0);
    // The existing physical-input switch invalidates the previous report;
    // a new capture for another KG50 connector starts its own watermark.
    service.reset_kg50_input();
    assert!(service.status().session_id.is_empty());
    let third = service.start_in_dir("KG50", 60, dir.clone()).unwrap();
    let mut selected = input(Some(0), network + 5, 1005);
    selected.sensor = "KG50";
    service.observe_source(selected);
    wait_samples(&service, 1);
    let done = finish(&service, &third);
    assert_eq!(done.rejected_samples, 0);
    std::fs::remove_dir_all(dir).unwrap();
}
