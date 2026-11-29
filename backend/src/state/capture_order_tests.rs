use super::*;
use std::time::{Duration, Instant};

#[test]
fn liveness_observations_keep_clock_domain_and_reject_backsteps() {
    let at = Instant::now();
    let mut status = BoardStatus {
        packet_count: 1,
        last_seen_ms: Some(100),
        last_seen_model_ms: Some(100),
        last_seen_instant: Some(at),
        ema_gap_ms: Some(20),
        warned: true,
    };
    assert!(!status.accepts_packet_at(at - Duration::from_millis(1), Some(200)));
    assert!(!status.accepts_packet_at(at + Duration::from_millis(1), Some(99)));
    assert!(!status.accepts_packet_at(at + Duration::from_millis(1), None));
    assert!(
        status.accepts_packet_at(at + Duration::from_millis(1), Some(100)),
        "a later real receipt in the same model tick remains valid liveness"
    );
    status.last_seen_model_ms = None;
    assert!(!status.accepts_packet_at(at + Duration::from_millis(1), Some(101)));
    assert!(status.accepts_packet_at(at + Duration::from_millis(1), None));
    status.packet_count = 0;
    assert!(
        status.accepts_packet_at(at + Duration::from_millis(1), Some(101)),
        "cached discovery is not an actual packet clock-domain anchor"
    );
}

#[test]
fn pending_barrier_uses_source_capture_not_late_receipt() {
    let at = Instant::now();
    let pending = PendingUmbilicalValveState {
        target: true,
        set_at: at + Duration::from_millis(10),
        simulation_ms: None,
    };
    let old = ConfirmedUmbilicalValveState::source_capture(
        true,
        at + Duration::from_millis(20),
        None,
        15,
    )
    .unwrap();
    assert!(
        !old.after_pending(&pending, at + Duration::from_millis(20), None),
        "source captured atT5 cannot confirm targetT10 even when receiptT20 is later"
    );
    let fresh =
        ConfirmedUmbilicalValveState::source_capture(true, at + Duration::from_millis(30), None, 5)
            .unwrap();
    assert!(fresh.after_pending(&pending, at + Duration::from_millis(30), None));
    assert!(
        !fresh.after_pending(&pending, at + Duration::from_secs(6), None),
        "expired source capture is not a new confirmation"
    );
    assert!(!fresh.fresh_at(at, None), "future capture is fail-closed");
}

#[test]
fn pending_barrier_rejects_model_domain_mismatch_equal_tick_and_backstep() {
    let at = Instant::now();
    let pending = PendingUmbilicalValveState {
        target: true,
        set_at: at,
        simulation_ms: Some(100),
    };
    let fresh = ConfirmedUmbilicalValveState::source_capture(
        true,
        at + Duration::from_millis(1),
        Some(101),
        0,
    )
    .unwrap();
    assert!(fresh.after_pending(&pending, at + Duration::from_millis(2), Some(102)));
    assert!(!fresh.after_pending(&pending, at + Duration::from_millis(2), Some(100)));
    assert!(!fresh.after_pending(&pending, at + Duration::from_millis(2), None));
    let equal = ConfirmedUmbilicalValveState {
        simulation_ms: Some(100),
        ..fresh
    };
    assert!(!equal.after_pending(&pending, at + Duration::from_millis(2), Some(102)));
    let wall = ConfirmedUmbilicalValveState {
        simulation_ms: None,
        ..fresh
    };
    assert!(!wall.after_pending(&pending, at + Duration::from_millis(2), None));
    let wall_pending = PendingUmbilicalValveState {
        simulation_ms: None,
        ..pending
    };
    assert!(!fresh.after_pending(&wall_pending, at + Duration::from_millis(2), Some(102)));
}

#[tokio::test]
async fn replacement_target_cannot_be_reconciled_by_prior_confirmation() {
    let state = super::tests::test_app_state().await;
    state.set_pending_umbilical_valve_state(0, false);
    state.set_umbilical_valve_state(0, false);
    state.set_pending_umbilical_valve_state(0, false);
    assert!(!state.reconcile_pending_umbilical_valve_state(0, false, Duration::from_secs(2)));
    assert_eq!(state.get_pending_umbilical_valve_state(0), Some(false));
    assert_eq!(state.get_umbilical_valve_state(0), None);
    assert!(
        state.reconcile_pending_umbilical_valve_state(0, false, Duration::ZERO),
        "explicit original timeout semantics remain"
    );
    assert_eq!(state.get_pending_umbilical_valve_state(0), None);
    assert_eq!(state.get_umbilical_valve_state(0), None);
}
