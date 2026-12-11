//! The Actions view's manual-stop check (Auto Cold Flow's availability): a
//! router core held for a moment by its worker never shows as "router busy",
//! a core that stays held does, and a pending Stop is never hidden.
use super::*;
use sedsnet::router::RouterConfig;
use std::time::Duration;

async fn host() -> (Arc<AppState>, crate::core_busy::hold::Holdable) {
    let state = crate::state::tests::test_app_state().await;
    let (router, holdable) =
        crate::core_busy::hold::router(RouterConfig::new([]).with_sender("GS"));
    state.topology_router.set(router).unwrap();
    (state, holdable)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn momentary_router_holds_never_read_as_busy() {
    let (state, holdable) = host().await;
    // Steady inputs, the router worker taking its core for 0-2 ms at a time
    // as routing passes do: every sample settles to Current.
    for pass in 0..400_u64 {
        let held = holdable.hold();
        let release = held.release_after(Duration::from_micros(pass % 2_000));
        assert_eq!(
            manual_stop_state_settled(&state, Duration::from_secs(2)),
            CurrentState::Current,
            "pass {pass}"
        );
        release.join().unwrap();
        assert_eq!(manual_stop_state_for_status(&state), CurrentState::Current);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_that_stays_held_reads_busy_and_a_pending_stop_stays_locked() {
    let (state, holdable) = host().await;
    let held = holdable.hold();
    // Never Current without a definite answer: still locked, with its reason.
    assert_eq!(
        manual_stop_state_for_status(&state),
        CurrentState::PendingBusy
    );
    drop(held);
    assert_eq!(manual_stop_state_for_status(&state), CurrentState::Current);
    // A requested Stop locks at once, held core or not.
    state.manual_abort_intent.request();
    assert_eq!(manual_stop_state_for_status(&state), CurrentState::Invalid);
    let held = holdable.hold();
    assert_eq!(manual_stop_state_for_status(&state), CurrentState::Invalid);
    drop(held);
}
