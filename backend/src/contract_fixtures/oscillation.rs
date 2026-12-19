//! The load-cell oscillation review (docs/loadcell-oscillation.md) of the
//! test-fire capture of `review_windows`: a viewer's review with the default
//! settings (`can_save: false`), a viewer's preview with a notch, the
//! viewer's refused save and an administrator's save. Series and spectra
//! are cut to their first points (the shape is what the UI decodes).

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
    shorten(&mut review);
    out.add("flight-review/oscillation", review);
    let settings =
        json!({"window": "burn", "notches": [{"freq_hz": 20.0, "q": 5.0}], "lowpass_hz": 60.0});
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
}
