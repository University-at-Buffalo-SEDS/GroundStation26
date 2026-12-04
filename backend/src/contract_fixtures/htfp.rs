//! HTFP live ingest (docs/integration/htfp-live-ingest.md): the documented
//! request and the handler's replies.

use super::*;
use crate::htfp_live::tests::{TEST_LOCK, batch, post, sample, station};

/// Times in a reply that follow the wall clock, and texts that name a
/// Valve Board fault another test may have reported moments ago.
const VOLATILE: &[&str] = &[
    "utc_ms",
    "server_utc_ms",
    "clock_skew_ms",
    "last_accepted_utc_ms",
    "last_batch_age_ms",
    "reason",
    "message",
];

pub(super) async fn htfp_live(out: &mut Fixtures) {
    let _guard = TEST_LOCK.lock().await;
    crate::htfp_live::reset_for_test();
    // The request as an HTFP client sends it (fixed times, 1 kHz).
    let mut example = batch(
        "htfp-boot-3f2a",
        (0..5)
            .map(|i| crate::htfp_live::SampleIn {
                utc_ms: T0 + i,
                kg1000: Some(0.42 + i as f64 * 0.01),
                kg50: Some(7.95),
                load_kg: Some(0.42 + i as f64 * 0.01),
                tank_psi: Some(612.4),
                chamber_psi: None,
            })
            .collect(),
    );
    example.seq = Some(4711);
    example.pressure_role = Some(crate::chamber_source::PressureRole::OxTank);
    out.add(
        "integration/htfp-live-request",
        serde_json::to_value(&example).unwrap(),
    );

    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 4_096).await;
    let now = crate::telemetry_task::displayed_network_utc_ms();
    let mut ok = batch(
        "htfp-boot-3f2a",
        (0..5).map(|i| sample(now - 10 + i)).collect(),
    );
    ok.samples[4].tank_psi = None;
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&ok).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-ok", reply);

    let ahead = batch("htfp-boot-3f2a", vec![sample(now + 60_000)]);
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&ahead).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-clock-skew", reply);

    let (status, _, reply) = post(&state, Some("htfp-token"), "{}".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    out.add("integration/htfp-live-reply-invalid", reply);

    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, mut reply) = call(app, "GET", crate::htfp_live::ROUTE, Some("viewer"), None).await;
    assert_eq!(status, StatusCode::OK);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-status", reply);

    // A second HTFP client while the first streams: refused.
    let other = batch("htfp-ui-2", vec![sample(now - 1)]);
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&other).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-stream-conflict", reply);
    // The first client stopped: the next stream takes over.
    crate::htfp_live::silence_stream_for_test();

    // The HTFP PT as the combustion chamber PT (pressure_role chamber).
    let mut chamber = batch(
        "htfp-boot-3f2b",
        (0..5)
            .map(|i| crate::htfp_live::SampleIn {
                utc_ms: T0 + i,
                kg1000: Some(0.42 + i as f64 * 0.01),
                kg50: Some(7.95),
                load_kg: Some(0.42 + i as f64 * 0.01),
                tank_psi: None,
                chamber_psi: Some(14.2),
            })
            .collect(),
    );
    chamber.seq = Some(12);
    chamber.pressure_role = Some(crate::chamber_source::PressureRole::Chamber);
    // As the HTFP sends it: the tank flag set too, which agrees with the role.
    chamber.tank_pressure_disabled = Some(true);
    out.add(
        "integration/htfp-live-request-chamber",
        serde_json::to_value(&chamber).unwrap(),
    );
    for (i, s) in chamber.samples.iter_mut().enumerate() {
        s.utc_ms = now - 5 + i as i64;
    }
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&chamber).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-chamber", reply);
    let mut contradiction = chamber.clone();
    contradiction.tank_pressure_disabled = Some(false);
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&contradiction).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    out.add("integration/htfp-live-reply-role-contradiction", reply);

    // The PT off, as the HTFP sends it: no pressure_role, the tank flag set, and
    // no pressure field in the samples.
    let mut off = chamber.clone();
    off.seq = Some(13);
    off.pressure_role = None;
    off.tank_pressure_disabled = Some(true);
    for (i, s) in off.samples.iter_mut().enumerate() {
        s.chamber_psi = None;
        s.tank_psi = None;
        s.utc_ms = T0 + 5 + i as i64;
    }
    out.add(
        "integration/htfp-live-request-off",
        serde_json::to_value(&off).unwrap(),
    );
    for (i, s) in off.samples.iter_mut().enumerate() {
        s.utc_ms = now + i as i64;
    }
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&off).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-off", reply);

    crate::htfp_live::reset_for_test();
    let busy_root = TestDirectory::new();
    let (busy, _rx) = station(&busy_root, 64).await;
    let full = batch(
        "htfp-boot-3f2a",
        (0..40).map(|i| sample(now - 50 + i)).collect(),
    );
    let (status, _, mut reply) = post(
        &busy,
        Some("htfp-token"),
        serde_json::to_string(&full).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-busy", reply);
}
