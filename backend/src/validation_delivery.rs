//! How a full-bay validation round's reliable delivery is judged.
//!
//! The latency bound is a measurement, not a gate on convergence: a round
//! that misses it is reported, then still observed to completion, and the
//! caller goes on with the remaining rounds. Stopping there left every board
//! on the late round's values for the rest of the run, because the following
//! rounds were never sent.

/// The result of one round's reliable delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoundDelivery {
    /// Every transmission went out and every destination ACK arrived within
    /// the latency bound.
    WithinBound { delivery_ms: u64 },
    /// The pending table cleared only after the bound. This is either a late
    /// ACK or retry exhaustion; the round has already been reported as a
    /// latency failure either way.
    Late { delivery_ms: u64 },
    /// Nothing cleared before the overall timeout.
    TimedOut,
}

impl RoundDelivery {
    pub(crate) fn within_bound(self) -> bool {
        matches!(self, Self::WithinBound { .. })
    }
}

/// One observation's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryStep {
    Waiting,
    /// The bound passed with destinations still pending. Reported once; the
    /// round keeps being observed.
    DeadlineMissed,
    Done(RoundDelivery),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DeliveryTracker {
    latency_limit_ms: u64,
    minimum_observation_ms: u64,
    timeout_ms: u64,
    delivery_ms: Option<u64>,
    deadline_missed: bool,
}

impl DeliveryTracker {
    pub(crate) fn new(latency_limit_ms: u64, minimum_observation_ms: u64, timeout_ms: u64) -> Self {
        Self {
            latency_limit_ms,
            minimum_observation_ms,
            timeout_ms,
            delivery_ms: None,
            deadline_missed: false,
        }
    }

    /// `delivered`: every expected type transmitted since the round began and
    /// none of its destinations is still pending.
    pub(crate) fn observe(&mut self, elapsed_ms: u64, delivered: bool) -> DeliveryStep {
        // Completion is an event: once all transmissions and their ACKs have
        // finished, later heartbeats/schema work cannot undo it or turn its
        // latency into the length of an unrelated quiet interval.
        if delivered {
            self.delivery_ms.get_or_insert(elapsed_ms);
        }
        // An empty pending table is not proof of an ACK: retry exhaustion
        // removes entries too. Report the miss at the deadline, while the
        // outstanding destinations are still observable, so a later empty
        // table can never be mistaken for an in-time completion.
        if self.delivery_ms.is_none() && elapsed_ms > self.latency_limit_ms && !self.deadline_missed
        {
            self.deadline_missed = true;
            return DeliveryStep::DeadlineMissed;
        }
        if let Some(delivery_ms) = self.delivery_ms {
            if self.deadline_missed || delivery_ms > self.latency_limit_ms {
                // Already a failure; nothing to gain from the settle period.
                return DeliveryStep::Done(RoundDelivery::Late { delivery_ms });
            }
            if elapsed_ms >= self.minimum_observation_ms {
                return DeliveryStep::Done(RoundDelivery::WithinBound { delivery_ms });
            }
        }
        if elapsed_ms >= self.timeout_ms {
            return DeliveryStep::Done(RoundDelivery::TimedOut);
        }
        DeliveryStep::Waiting
    }
}

/// Whether a pending reliable row belongs to a round that wrote
/// `round_packets` (each type with its write's packet id, None when the id
/// could not be read: then every row of that type counts).
pub(crate) fn is_round_packet<T: PartialEq + Copy>(
    round_packets: &[(T, Option<u64>)],
    data_type: T,
    packet_id: u64,
) -> bool {
    round_packets
        .iter()
        .any(|(ty, id)| *ty == data_type && id.is_none_or(|id| id == packet_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: u64 = 500;
    const SETTLE: u64 = 1_000;
    const TIMEOUT: u64 = 30_000;

    /// Feeds 10 ms polls until the tracker finishes. `acked_at`: when the
    /// last destination ACK arrives (None: never).
    fn run(acked_at: Option<u64>) -> (Vec<(u64, DeliveryStep)>, RoundDelivery) {
        let mut tracker = DeliveryTracker::new(LIMIT, SETTLE, TIMEOUT);
        let mut events = Vec::new();
        let mut elapsed = 0;
        loop {
            let delivered = acked_at.is_some_and(|at| elapsed >= at);
            match tracker.observe(elapsed, delivered) {
                DeliveryStep::Waiting => {}
                DeliveryStep::Done(outcome) => return (events, outcome),
                step => events.push((elapsed, step)),
            }
            elapsed += 10;
        }
    }

    #[test]
    fn an_in_time_round_settles_within_bound() {
        let (events, outcome) = run(Some(210));
        assert!(events.is_empty());
        assert_eq!(outcome, RoundDelivery::WithinBound { delivery_ms: 210 });
        assert!(outcome.within_bound());
    }

    /// The CI failure: one FLIGHT_STATE ACK arrived just after the 500 ms
    /// bound. The miss is reported once, at the deadline, but the round is
    /// not over: it is followed until the ACK lands and comes back Late, so
    /// the caller sends the remaining rounds instead of abandoning them.
    #[test]
    fn a_delayed_ack_reports_the_miss_and_still_completes() {
        let (events, outcome) = run(Some(1_400));
        assert_eq!(events, vec![(510, DeliveryStep::DeadlineMissed)]);
        assert_eq!(outcome, RoundDelivery::Late { delivery_ms: 1_400 });
        assert!(!outcome.within_bound());
    }

    #[test]
    fn a_round_that_never_clears_times_out_after_one_report() {
        let (events, outcome) = run(None);
        assert_eq!(events, vec![(510, DeliveryStep::DeadlineMissed)]);
        assert_eq!(outcome, RoundDelivery::TimedOut);
    }

    /// A coarse poll can first see completion after the bound without ever
    /// observing the pending deadline; that is still a late round.
    #[test]
    fn completion_first_seen_after_the_bound_is_late() {
        let mut tracker = DeliveryTracker::new(LIMIT, SETTLE, TIMEOUT);
        assert_eq!(tracker.observe(0, false), DeliveryStep::Waiting);
        assert_eq!(
            tracker.observe(600, true),
            DeliveryStep::Done(RoundDelivery::Late { delivery_ms: 600 })
        );
    }

    /// Later traffic cannot undo a recorded in-time completion.
    #[test]
    fn completion_is_an_event() {
        let mut tracker = DeliveryTracker::new(LIMIT, SETTLE, TIMEOUT);
        assert_eq!(tracker.observe(200, true), DeliveryStep::Waiting);
        assert_eq!(tracker.observe(700, false), DeliveryStep::Waiting);
        assert_eq!(
            tracker.observe(1_000, false),
            DeliveryStep::Done(RoundDelivery::WithinBound { delivery_ms: 200 })
        );
    }

    /// Board qualification 2026-12-06: the FLIGHT_STATE settle re-send went
    /// out mid-round, and its pending ACK was counted as the round's. Only
    /// the round's own writes count; other types never do.
    #[test]
    fn only_the_rounds_own_writes_are_its_pending_deliveries() {
        let round = [(1u32, Some(10)), (2, Some(20)), (3, None)];
        assert!(is_round_packet(&round, 1, 10));
        assert!(is_round_packet(&round, 2, 20));
        assert!(!is_round_packet(&round, 1, 11), "a later write of the type");
        assert!(!is_round_packet(&round, 4, 10), "another type");
        assert!(
            is_round_packet(&round, 3, 99),
            "unknown id: every row counts"
        );
    }
}
