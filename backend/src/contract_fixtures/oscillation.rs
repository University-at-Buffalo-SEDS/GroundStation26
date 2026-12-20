//! The load-cell FFT analysis (docs/loadcell-oscillation.md) of the
//! test-fire capture of `review_windows`: a viewer's analysis with the
//! default settings (the recommended filter, `can_save: false`), a viewer's
//! manual preview, the viewer's refused save and an administrator's save; a
//! custom FFT run with every advanced option, a run plan, and an
//! administrator's saved run. Series and spectra are cut to their first
//! points (the shape is what the UI decodes).

use super::*;

/// Keeps the first few points of every long array the review serves.
fn shorten(value: &mut Value) {
    const KEEP: usize = 6;
    if let Some(map) = value.as_object_mut() {
        for key in [
            "spectrum",
            "spectrum_filtered",
            "raw",
            "filtered",
            "thrust_raw",
            "thrust_filtered",
            "times_s",
            "freqs_hz",
            "db",
            "pre_floor",
            "coherence",
            "phase_deg",
            "transfer",
            "signals",
        ] {
            if let Some(items) = map.get_mut(key).and_then(Value::as_array_mut) {
                items.truncate(KEEP);
            }
        }
        for v in map.values_mut() {
            shorten(v);
        }
    } else if let Some(items) = value.as_array_mut() {
        items.iter_mut().for_each(shorten);
    }
}

pub(super) async fn loadcell_oscillation(app: &axum::Router, out: &mut Fixtures) {
    let id = crate::recording_store::RecordingId::event_id(
        crate::recording_store::EventKind::Launch,
        "2027-01-15_09-00-00_fire",
    );
    let base = format!("/api/flight_review/recording/{id}/oscillation");
    let mut review = get_ok(app, &base, Some("viewer")).await;
    assert_eq!(review["can_save"], false, "{review}");
    assert_eq!(review["settings_origin"], "default");
    assert_eq!(review["mode"], "auto", "{review}");
    shorten(&mut review);
    out.add("flight-review/oscillation", review);
    let settings = json!({"window": "burn", "mode": "manual", "notches": [{"freq_hz": 20.0, "q": 5.0}], "lowpass_hz": 60.0});
    let (status, mut preview) = call(
        app.clone(),
        "POST",
        &format!("{base}/preview"),
        Some("viewer"),
        Some(settings.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["derived"].as_array().map(Vec::len), Some(4));
    shorten(&mut preview);
    out.add("flight-review/oscillation-preview", preview);
    let (status, refused) = call(
        app.clone(),
        "PUT",
        &format!("{base}/settings"),
        Some("viewer"),
        Some(settings.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    out.add("flight-review/oscillation-save-refused", refused);
    out.add(
        "flight-review/oscillation-settings.request",
        settings.clone(),
    );
    let (status, mut saved) = call(
        app.clone(),
        "PUT",
        &format!("{base}/settings"),
        Some("administrator"),
        Some(settings),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["settings_origin"], "saved");
    pin_fields(&mut saved, &["saved_ms"]);
    shorten(&mut saved);
    out.add("flight-review/oscillation-saved", saved);
    let run = json!({
        "label": "Welch 0.5 s",
        "signal": "kg1000",
        "source": "merged",
        "range": "burn",
        "window": "blackman_harris",
        "method": "welch",
        "segment_s": 0.5,
        "overlap_pct": 50.0,
        "pad": 2,
        "detrend": "linear",
        "scale": "psd",
        "confidence_pct": 95.0,
        "adc_bits": 24.0,
        "adc_span": 2000.0,
        "pre_floor": true,
        "cross_signal": "kg50",
        "zoom_from_hz": 10.0,
        "zoom_to_hz": 30.0,
        "zoom_points": 201
    });
    out.add("flight-review/oscillation-fft.request", run.clone());
    let (status, mut result) = call(
        app.clone(),
        "POST",
        &format!("{base}/fft"),
        Some("viewer"),
        Some(run.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    shorten(&mut result);
    out.add("flight-review/oscillation-fft", result);
    let plan = json!({"spec": run.clone(), "sample_rate_hz": 1000.0, "samples": 5001});
    let (status, plan_out) = call(
        app.clone(),
        "POST",
        "/api/flight_review/fft_plan",
        Some("viewer"),
        Some(plan.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan_out}");
    out.add("flight-review/fft-plan.request", plan);
    out.add("flight-review/fft-plan", plan_out);
    let (status, mut saved_run) = call(
        app.clone(),
        "PUT",
        &format!("{base}/runs"),
        Some("administrator"),
        Some(run),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved_run}");
    pin_fields(&mut saved_run, &["saved_ms"]);
    out.add("flight-review/oscillation-runs", saved_run);
}
