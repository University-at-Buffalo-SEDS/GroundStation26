//! PB's Aborted FLIGHT_STATE copy for `manual_abort_resend`: sending it and
//! what a refusal does.
use super::Armed;
use sedsnet::router::Router;

/// What became of PB's Aborted FLIGHT_STATE copy.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PbSend {
    Sent,
    /// A FLIGHT_STATE row is pending (queued after this pass looked): tried
    /// again, at most once a second, once it clears.
    Retry,
    /// The send was refused: tried again at most once a second, for at most
    /// `PB_REFUSED_GIVE_UP_MS`.
    Refused(String),
    /// No Aborted value of the station's to send.
    Nothing,
}

/// PB's Aborted FLIGHT_STATE copy refused this long since the first refusal
/// is given up: the same bound as a board no ABORT is addressed to. About
/// 30 tries at once a second outlast a briefly busy SDK core or a full
/// queue; a refusal that lasts this long is not transient, and the press
/// must end.
const PB_REFUSED_GIVE_UP_MS: u64 = 30_000;

#[cfg(test)]
thread_local! {
    /// Tests: refuse PB's FLIGHT_STATE send as the SDK would.
    pub(crate) static PB_REFUSE_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// `result` of `resend_operator_aborted_flight_state`: its Ok(false) also
/// means a FLIGHT_STATE row is pending, read again here.
pub(super) fn pb_send_outcome(router: &Router, result: anyhow::Result<bool>) -> PbSend {
    match result {
        Ok(true) => PbSend::Sent,
        Ok(false) => {
            let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
            if router
                .export_reliable_pending_stats()
                .iter()
                .any(|row| row.data_type == ty)
            {
                PbSend::Retry
            } else {
                PbSend::Nothing
            }
        }
        Err(error) => PbSend::Refused(error.to_string()),
    }
}

/// Sends PB's copy (`resend_operator_aborted_flight_state`).
pub(super) fn send_pb_copy(router: &Router) -> PbSend {
    #[cfg(test)]
    if PB_REFUSE_FOR_TEST.with(|refuse| refuse.get()) {
        return pb_send_outcome(router, Err(anyhow::anyhow!("refused (test)")));
    }
    pb_send_outcome(
        router,
        crate::network_variables::resend_operator_aborted_flight_state(router),
    )
}

/// The refusal streak restarts after any other outcome or PB's time away;
/// this bound, counted from the press's first refusal, never does. A PB
/// that flaps away and back, or a send that alternates between a pending
/// row and a refusal, still ends: four streaks' worth.
const PB_REFUSED_PRESS_MS: u64 = 120_000;

/// PB's copy (`pb`, PB's bit if it is owed one) was refused at `now_ms`:
/// tried again at most once a second; the first refusal is logged, and the
/// copy (and the RF/FC FLIGHT_STATE follow-up) is given up
/// `PB_REFUSED_GIVE_UP_MS` into a refusal streak, or `PB_REFUSED_PRESS_MS`
/// after the press's first refusal.
pub(super) fn refused(armed: &mut Armed, pb: u8, now_ms: u64, error: &str) {
    armed.pb_refused_ms = Some(now_ms);
    let since = *armed.pb_refused_since.get_or_insert_with(|| {
        log::warn!("Aborted FLIGHT_STATE send refused: {error}; retrying");
        now_ms
    });
    let first = *armed.pb_first_refused.get_or_insert(now_ms);
    let streak = now_ms.saturating_sub(since) >= PB_REFUSED_GIVE_UP_MS;
    if streak || now_ms.saturating_sub(first) >= PB_REFUSED_PRESS_MS {
        armed.flight_state_owed = false;
        armed.given_up |= pb;
        let span = if streak {
            "for 30 s"
        } else {
            "for 120 s since the first refusal"
        };
        log::error!("Aborted FLIGHT_STATE refused {span} ({error}): PB's copy given up");
    } else {
        log::debug!("Aborted FLIGHT_STATE send refused again: {error}");
    }
}
