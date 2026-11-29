//! Primary-owned, cancellation-independent verified recovery. An SDK delivery
//! receipt is never board completion. No recovery runs during status viewing.
use super::*;
use crate::{
    launch_history::{
        RecoveryFence, RecoveryIntent, RecoveryIntentKind, RecoveryPending, RecoveryTarget,
    },
    operator_queue::Token,
};
use std::{collections::VecDeque, sync::atomic::Ordering};
use tokio::task::JoinHandle;

mod confirm;
mod host_admission;
mod prepare;
mod query;
mod quiesce;
mod run;
mod types;
pub(crate) use types::*;
// Explicit: `super::*` also brings a `Runtime`; this one is the coordinator's.
pub(super) use confirm::*;
pub(crate) use host_admission::*;
pub(super) use prepare::*;
use query::*;
pub(crate) use quiesce::*;
pub(crate) use run::*;
pub(super) use types::Runtime;

const CONFIRM_TTL: Duration = Duration::from_secs(30);
const QUIESCE_TTL: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(500);
/// A prepare's fresh queries, first asks and re-asks of readbacks past half
/// their freshness together, end within this (wall-scaled in simulation).
const PREPARE_QUERY_BUDGET: Duration = Duration::from_secs(30);
const _: () =
    assert!(POLL.as_millis() * super::exchange::POLL_BUDGET as u128 > QUERY_TTL.as_millis());
/// Wall-clock waits on a board's network reply (fresh query, SDK delivery
/// drain, poll cadence). A firmware_sim bay runs many times slower than real
/// time, so these stretch with GS_SIM_WALL_FRESHNESS_SCALE in simulator
/// builds only; every other build keeps the operational value. Local host
/// waits (journal, proxy lease, receiver drain) are never stretched.
fn network_wait(base: Duration) -> Duration {
    crate::sim_freshness::wall(base)
}
#[cfg(test)]
#[path = "coordinator_c_board_tests.rs"]
mod c_board_ordering_tests;
#[cfg(test)]
#[path = "coordinator_control_drain_tests.rs"]
mod control_drain_tests;
#[cfg(test)]
#[path = "coordinator_prepare_admission_tests.rs"]
mod prepare_admission_tests;
#[cfg(test)]
#[path = "coordinator_query_reask_tests.rs"]
mod query_reask_tests;
#[path = "station_recover.rs"]
pub(crate) mod station_recover;

#[cfg(test)]
mod network_wait_tests {
    use super::*;
    /// Only a firmware_sim (non test-fire, non Pi) build may stretch the waits
    /// on a board's network reply; every other build keeps 15 s / 12 s / 500 ms.
    #[test]
    fn network_waits_keep_operational_values_outside_simulator_builds() {
        let scale = crate::sim_freshness::scale() as u32;
        if !crate::sim_freshness::scaling_build() {
            assert_eq!(scale, 1);
        }
        assert_eq!(network_wait(QUERY_TTL), QUERY_TTL * scale);
        assert_eq!(network_wait(QUIESCE_TTL), QUIESCE_TTL * scale);
        assert_eq!(network_wait(POLL), POLL * scale);
        assert_eq!(QUERY_TTL, Duration::from_secs(15));
        assert_eq!(QUIESCE_TTL, Duration::from_secs(12));
        assert_eq!(POLL, Duration::from_millis(500));
    }
}

#[cfg(test)]
mod explicit_launch_reset_tests;

#[cfg(test)]
mod shutdown_durability_tests;

#[cfg(test)]
mod tests;
