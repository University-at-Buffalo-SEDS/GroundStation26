//! The analysis export ZIP and the custom-run routes, on synthetic data.
use super::custom::RunSpec;
use super::tests::{SHAKE, ctx, inputs};
use super::*;
use crate::spectral::estimate::Method;

fn file<'a>(files: &'a [(String, Vec<u8>)], name: &str) -> &'a str {
    let bytes = &files
        .iter()
        .find(|f| f.0 == name)
        .unwrap_or_else(|| panic!("no {name}"))
        .1;
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn the_export_zip_holds_every_file_with_its_settings() {
    let rec = inputs(SHAKE);
    let c = compute(&rec, &Settings::default(), ctx()).unwrap();
    let (t0, _, end) = burn_reference(&rec).unwrap();
    let spec = RunSpec {
        label: "Welch 1 s".into(),
        method: Method::Welch,
        ..RunSpec::default()
    };
    let run = custom::run(&rec, None, t0, end, &spec).unwrap();
    let files = crate::flight_review::zip::read(&export::zip(&c, &[run], 0));
    let names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
    for want in export::FILES.iter().copied().chain([
        "readings-kg1000.csv",
        "readings-kg1000-resampled.csv",
        "readings-kg50.csv",
        "spectrogram-kg1000.csv",
        "runs/01-welch_1_s.csv",
    ]) {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    // The full-resolution FFT: every bin, raw and filtered, and its header.
    let fft = file(&files, "fft.csv");
    for key in [
        "n,",
        "rate_hz,1000",
        "fft_size,",
        "window,Blackman-Harris (4-term)",
        "detrend,linear",
        "step_hz,",
        "resolution_hz,",
        "enbw_bins,",
    ] {
        assert!(fft.contains(key), "{key}");
    }
    let bins = c.channels[0].spectrum.as_ref().unwrap().plan.bins;
    assert_eq!(
        fft.lines().filter(|l| l.starts_with("kg1000,")).count(),
        bins
    );
    let row = fft.lines().find(|l| l.starts_with("kg1000,")).unwrap();
    assert_eq!(row.split(',').count(), 6);
    assert!(
        row.split(',').all(|v| !v.is_empty()),
        "raw and filtered: {row}"
    );
    // The readings as read carry their source; the resampled ones the filter.
    let read = file(&files, "readings-kg1000.csv");
    assert!(read.contains("t_s,kg1000_kg,source,source_id"));
    assert!(
        read.lines()
            .nth(3)
            .unwrap()
            .ends_with("board SD (DAQ),daq_sd")
    );
    assert_eq!(
        read.lines()
            .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
            .count(),
        c.channels[0].read.len()
    );
    let resampled = file(&files, "readings-kg1000-resampled.csv");
    assert!(resampled.contains("# filter,Notch 37"));
    // Thrust and burn curve carry the filter settings.
    let thrust = file(&files, "thrust.csv");
    assert!(thrust.contains("# filter_mode,Recommended") && thrust.contains("# notch_hz,"));
    assert!(thrust.contains("t_s,thrust_cleaned_n,thrust_filtered_n"));
    let curve = file(&files, "burn-curve.csv");
    assert!(curve.starts_with("# burn curve (filtered)"));
    // The report JSON is the analysis as served.
    let back: Analysis = serde_json::from_str(file(&files, "report.json")).unwrap();
    assert_eq!(back, c.analysis);
    let readme = file(&files, "README.txt");
    assert!(readme.contains("Welch 1 s") && readme.contains("Parseval"));
    assert!(file(&files, "runs/01-welch_1_s.csv").contains("# method,welch"));
}

/// The routes on a saved test-fire capture: viewers run, download and plan;
/// only an administrator saves or removes runs.
#[tokio::test]
async fn custom_run_routes_serve_viewers_and_guard_saving() {
    use crate::fire_archive::tests::{call, http_state};
    use axum::http::StatusCode;
    let state = http_state().await;
    let root = crate::recording_export::directory(&state);
    let name = "2027-02-02_10-00-00_fft_runs";
    crate::burn_report::tests::capture_folder(&root, name, "test_fire", true).await;
    let id = crate::recording_store::RecordingId::event_id(
        crate::recording_store::EventKind::Launch,
        name,
    );
    let base = format!("/api/flight_review/recording/{id}/oscillation");
    let spec = r#"{"label":"Welch","method":"welch","segment_s":0.5,"confidence_pct":95}"#;
    let (status, _) = call(&state, "POST", &format!("{base}/fft"), None, spec).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = call(
        &state,
        "POST",
        &format!("{base}/fft"),
        Some("viewer-token"),
        spec,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["label"], "Welch");
    assert_eq!(body["plan"]["method"], "welch");
    assert!(body["confidence"]["upper"].as_f64().unwrap() > 1.0);
    let (status, body) = call(
        &state,
        "POST",
        &format!("{base}/fft"),
        Some("viewer-token"),
        r#"{"pad":12}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = call(
        &state,
        "POST",
        "/api/flight_review/fft_plan",
        Some("viewer-token"),
        r#"{"spec":{"method":"welch","segment_s":1.0,"overlap_pct":50},"sample_rate_hz":1000,"samples":5001}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["averages"], 9);
    assert_eq!(body["bins"], 2001);
    let (status, body) = call(
        &state,
        "POST",
        "/api/flight_review/fft_plan",
        Some("viewer-token"),
        r#"{"spec":{"method":"welch","segment_s":10.0},"sample_rate_hz":1000,"samples":5001}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("longer than the range")
    );
    for token in ["viewer-token", "op-token"] {
        let (status, _) = call(&state, "PUT", &format!("{base}/runs"), Some(token), spec).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, body) = call(
        &state,
        "PUT",
        &format!("{base}/runs"),
        Some("admin-token"),
        spec,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runs"][0]["id"], "run-1");
    let (_, body) = call(&state, "GET", &base, Some("viewer-token"), "").await;
    assert_eq!(body["runs"][0]["spec"]["label"], "Welch");
    assert_eq!(body["mode"], "auto");
    assert!(body["fft"]["windows"].as_array().unwrap().len() == 9);
    let (status, _) = call(
        &state,
        "DELETE",
        &format!("{base}/runs/run-1"),
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = call(
        &state,
        "DELETE",
        &format!("{base}/runs/run-1"),
        Some("admin-token"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runs"].as_array().unwrap().len(), 0);
    let (status, _) = call(
        &state,
        "DELETE",
        &format!("{base}/runs/run-1"),
        Some("admin-token"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
