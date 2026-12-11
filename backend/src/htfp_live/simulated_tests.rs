//! Simulated HTFP data (feature `simulated_flag`: batch `simulated: true`, or
//! a `SIM-` stream_id) is recorded and shown as sender `HTFP_SIM` with a
//! `{"simulated":true}` payload, and never feeds the fire tank pressure
//! selection, the chamber source (so the DAQ chamber card stand-in), or the
//! burn report (so its burn window). An old client sending neither is real.
use super::tests::{TEST_LOCK, batch, post, sample, station};
use super::*;
use crate::recording_export::tests::TestDirectory;
use tokio::sync::mpsc;

/// (data_type, sender, payload) of every recorded row.
fn written(
    state: &AppState,
    rx: &mut mpsc::Receiver<DbQueueItem>,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    loop {
        queue::drain(state);
        let mut any = false;
        while let Ok(item) = rx.try_recv() {
            any = true;
            if let DbQueueItem::Write(DbWrite::Telemetry {
                data_type,
                sender_id,
                payload_json,
                ..
            }) = item
            {
                out.push((data_type, sender_id, payload_json));
            }
        }
        if !any && queue::snapshot().queued == 0 {
            return out;
        }
    }
}

fn shown_senders(state: &AppState) -> Vec<String> {
    state
        .recent_telemetry_cache
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.sender_id.starts_with(SOURCE))
        .map(|r| r.sender_id.clone())
        .collect()
}

/// A tank-role batch with raw volts.
fn tank_batch(stream_id: &str, simulated: bool) -> Batch {
    let now = now_ms();
    let mut b = batch(
        stream_id,
        (0..60)
            .map(|i| SampleIn {
                kg1000_v: Some(0.001),
                kg50_v: Some(-0.0002),
                pt_v: Some(1.5),
                ..sample(now - 80 + i)
            })
            .collect(),
    );
    b.simulated = simulated;
    b
}

async fn assert_simulated(stream_id: &str, simulated_field: bool) {
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    let b = tank_batch(stream_id, simulated_field);
    let body = serde_json::to_string(&b).unwrap();
    assert_eq!(body.contains("\"simulated\""), simulated_field);
    let (code, _, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["simulated"], true);
    assert!(
        reply["features"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("simulated_flag"))
    );
    let rows = written(&state, &mut rx);
    for data_type in [
        DATA_TYPE,
        "HTFP_KG1000_V",
        "HTFP_KG50_V",
        "HTFP_PT_V",
        station_cal::SOURCE_DATA_TYPE,
    ] {
        let of_type: Vec<_> = rows.iter().filter(|(t, _, _)| t == data_type).collect();
        assert!(!of_type.is_empty(), "{data_type} recorded");
        assert!(
            of_type
                .iter()
                .all(|(_, sender, payload)| sender == SIM_SOURCE && payload == SIM_PAYLOAD),
            "{data_type}: {of_type:?}"
        );
    }
    assert!(
        rows.iter().all(|(_, sender, _)| sender != SOURCE),
        "nothing recorded as the real HTFP"
    );
    assert!(
        rows.iter()
            .all(|(t, _, _)| t != tank_source::SELECTED_DATA_TYPE),
        "no fire tank pressure trace from simulated data"
    );
    let shown = shown_senders(&state);
    assert!(!shown.is_empty());
    assert!(shown.iter().all(|s| s == SIM_SOURCE), "{shown:?}");
    let status = status(&state, now_ms());
    assert!(status.simulated);
    assert_eq!(
        status.ingest.recent_batches.last().map(|b| b.simulated),
        Some(true)
    );
    // The fire tank pressure selection never sees the simulated PT.
    assert_eq!(reply["tank_pressure_source"]["htfp_present"], false);
    assert_ne!(reply["tank_pressure_source"]["source"], "htfp");
    assert_ne!(
        status.tank_pressure_source.source(),
        tank_source::Source::Htfp
    );
}

#[tokio::test]
async fn simulated_true_is_recorded_and_shown_as_simulated() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    assert_simulated("htfp-boot-1", true).await;
}

#[tokio::test]
async fn a_sim_stream_id_is_simulated_without_the_field() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    assert_simulated("SIM-soak-2026-12-08T05:00:00Z", false).await;
}

#[tokio::test]
async fn an_old_client_without_either_is_real() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    let body = serde_json::to_string(&tank_batch("htfp-boot-2", false)).unwrap();
    assert!(!body.contains("simulated"));
    let (code, _, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["simulated"], false);
    let rows = written(&state, &mut rx);
    let htfp: Vec<_> = rows
        .iter()
        .filter(|(t, _, _)| t.starts_with("HTFP_"))
        .collect();
    assert!(!htfp.is_empty());
    assert!(
        htfp.iter()
            .all(|(_, sender, payload)| sender == SOURCE && payload == "[]")
    );
    // With no Valve Board PT the real HTFP PT is the fire tank pressure.
    assert_eq!(reply["tank_pressure_source"]["htfp_present"], true);
    assert!(
        rows.iter()
            .any(|(t, _, _)| t == tank_source::SELECTED_DATA_TYPE)
    );
    assert!(!status(&state, now_ms()).simulated);
}

#[tokio::test]
async fn simulated_chamber_data_never_becomes_the_chamber_source_or_stand_in() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    let now = now_ms();
    let mut b = batch(
        "SIM-chamber",
        (0..50).map(|i| sample(now - 60 + i)).collect(),
    );
    b.pressure_role = Some(PressureRole::Chamber);
    b.tank_pressure_disabled = None;
    for s in &mut b.samples {
        s.tank_psi = None;
        s.chamber_psi = Some(350.0);
    }
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    // A real HTFP with this batch is the chamber source (the DAQ is absent):
    // tests::chamber_role_batches_are_recorded_and_reported_with_the_chamber_source.
    assert_ne!(reply["chamber_pressure_source"]["source"], "htfp");
    assert_eq!(reply["chamber_pressure_source"]["htfp_present"], false);
    let status = status(&state, now_ms());
    assert!(!status.chamber_stand_in);
    assert_ne!(
        status.chamber_pressure_source.selected.source,
        crate::chamber_source::HTFP
    );
    assert!(
        written(&state, &mut rx)
            .iter()
            .all(|(t, sender, _)| sender != "DAQ" && t != "COMBUSTION_CHAMBER_PRESSURE")
    );
}

#[test]
fn the_burn_report_never_reads_simulated_rows() {
    let mut inputs = crate::burn_report::Inputs::default();
    for i in 0..100 {
        inputs.push_gs(
            1_000 + i,
            DATA_TYPE,
            SIM_SOURCE,
            &[Some(500.0), Some(1.0), Some(501.0), None, Some(300.0)],
        );
    }
    assert!(
        inputs.htfp_live.is_empty(),
        "simulated rows never reach the report (nor its burn window)"
    );
    inputs.push_gs(
        2_000,
        DATA_TYPE,
        SOURCE,
        &[Some(500.0), Some(1.0), Some(501.0), None, Some(300.0)],
    );
    assert!(
        !inputs.htfp_live.is_empty(),
        "the real HTFP's rows are read"
    );
}
