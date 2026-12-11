use super::*;

#[test]
fn source_capture_backdates_model_and_monotonic_clocks_without_fallback() {
    let receipt = std::time::Instant::now();
    let sample =
        ConfirmedUmbilicalValveState::source_capture(false, receipt, Some(3000), 1500).unwrap();
    assert!(!sample.on);
    assert_eq!(sample.simulation_ms, Some(1500));
    assert_eq!(
        sample.received_at,
        receipt - std::time::Duration::from_millis(1500)
    );
    let unsynchronized =
        ConfirmedUmbilicalValveState::source_capture(true, receipt, None, 100).unwrap();
    assert_eq!(unsynchronized.simulation_ms, None);
    assert_eq!(
        unsynchronized.received_at,
        receipt - std::time::Duration::from_millis(100)
    );
    assert!(ConfirmedUmbilicalValveState::source_capture(true, receipt, Some(0), 1).is_none());
    assert!(
        ConfirmedUmbilicalValveState::source_capture(true, receipt, Some(6000), 5001).is_none()
    );
}
