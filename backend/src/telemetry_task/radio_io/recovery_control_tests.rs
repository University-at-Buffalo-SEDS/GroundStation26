use super::*;
fn frame(name: &str) -> Vec<u8> {
    let payload = vec![1u8; if name == "KG50" { 4 } else { 1 }];
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            123,
            Arc::from(payload),
        )
        .unwrap(),
    )
    .to_vec()
}
fn sdt(kind: u8, body: &[u8]) -> Vec<u8> {
    crate::side_frame_test_support::side_frame(kind, body)
}
#[test]
fn continuous_100hz_sdt_samples_and_ack_ownership_do_not_hold_recovery() {
    let activity = TransportTxActivity::default();
    let classifier = RecoveryFrameClassifier::default();
    let mut held = Vec::new();
    let mut template = vec![9];
    template.extend(frame("KG50"));
    assert!(!classifier.classify(&sdt(1, &template)));
    for _ in 0..100 {
        let bytes = sdt(2, &[0, 9, 3]);
        activity
            .try_enqueue_owned(classifier.classify(&bytes), bytes, |b| {
                held.push(b);
                Ok(())
            })
            .unwrap();
    }
    let ack = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            123,
            Arc::from(1u64.to_le_bytes()),
        )
        .unwrap(),
    )
    .to_vec();
    activity
        .try_enqueue_owned(classifier.classify(&ack), ack, |b| {
            held.push(b);
            Ok(())
        })
        .unwrap();
    assert!(activity.has_pending());
    assert!(!activity.has_pending_control());
    for bytes in &held {
        activity.complete_frame(bytes);
    }
    assert!(!activity.has_pending());
    assert!(!activity.has_pending_control());
}
#[test]
fn actual_sdk_100hz_sdt_stream_retains_total_ownership_without_recovery_control() {
    use sedsnet::router::{RouterConfig, RouterSideOptions};
    crate::telemetry_schema::initialize().unwrap();
    let activity = Arc::new(TransportTxActivity::default());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let output = captured.clone();
    let owner = activity.clone();
    let classifier = RecoveryFrameClassifier::default();
    let router = Router::new_with_clock(RouterConfig::default(), Box::new(|| 0));
    router.add_side_packed_with_options(
        "recovery_sdt",
        move |wire| {
            owner.try_enqueue_owned(classifier.classify(wire), wire.to_vec(), |bytes| {
                output.lock().unwrap().push(bytes);
                Ok(())
            })
        },
        RouterSideOptions::default()
            .with_small_packet_transport(128)
            .with_point_to_point(),
    );
    for tick in 0..100u64 {
        router
            .tx(Packet::new(
                crate::telemetry_schema::data_type("KG50"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "DAQ",
                tick * 10,
                Arc::from((tick as f32).to_le_bytes()),
            )
            .unwrap())
            .unwrap();
    }
    let held = captured.lock().unwrap();
    assert!(
        held.len() >= 100,
        "actual SDK callbacks, not handwritten frames"
    );
    assert!(
        held.iter().any(|bytes| bytes.starts_with(b"\x60")),
        "SDK emits a real template"
    );
    assert!(
        held.iter()
            .any(|bytes| sedsnet::side_peek::is_side_compact_frame(bytes)),
        "SDK emits real compact samples"
    );
    assert!(activity.has_pending());
    assert!(
        !activity.has_pending_control(),
        "100Hz source samples cannot block recovery"
    );
    for bytes in held.iter() {
        activity.complete_frame(bytes);
    }
    assert!(!activity.has_pending());
    assert!(!activity.has_pending_control());
}
#[test]
fn template_rebind_does_not_reclassify_old_accepted_frame_and_unknown_stays_control() {
    let activity = TransportTxActivity::default();
    let classifier = RecoveryFrameClassifier::default();
    let mut held = Vec::new();
    let mut data = vec![9];
    data.extend(frame("KG50"));
    assert!(!classifier.classify(&sdt(1, &data)));
    let bytes = sdt(2, &[0, 9, 3]);
    activity
        .try_enqueue_owned(classifier.classify(&bytes), bytes.clone(), |b| {
            held.push(b);
            Ok(())
        })
        .unwrap();
    let mut command = vec![9];
    command.extend(frame("VALVE_COMMAND"));
    assert!(classifier.classify(&sdt(1, &command)));
    activity
        .try_enqueue_owned(classifier.classify(&bytes), bytes, |b| {
            held.push(b);
            Ok(())
        })
        .unwrap();
    assert!(activity.has_pending_control());
    activity.complete_frame(&held[0]);
    assert!(activity.has_pending_control());
    activity.complete_frame(&held[1]);
    assert!(!activity.has_pending_control());
    assert!(classifier.classify(&sdt(2, &[0, 99, 1])));
    assert!(classifier.classify(&[1, 2, 3]));
}
