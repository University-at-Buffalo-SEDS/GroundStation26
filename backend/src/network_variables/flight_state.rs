//! Flight state publication, settled resends and admitted launch commits.

use super::*;

pub fn set_flight_state(router: &Router, state: u8) -> Result<()> {
    set_flight_state_at(router, state, control_stamp(router)?)
}
/// A write stamped like an ordinary control (`system_clock::control_packet_stamp`):
/// network UTC with its epoch once established, else the station's wall
/// clock. Testing's Startup declaration uses it: Testing establishes no network
/// time of its own, so `set_flight_state` (network UTC required) never ran there.
pub(crate) fn set_flight_state_control_stamped(router: &Router, state: u8) -> Result<()> {
    set_flight_state_at(
        router,
        state,
        crate::system_clock::control_packet_stamp(router),
    )
}
/// An RRLS writes FLIGHT_STATE only for its operator's takeover Abort (and that
/// write's re-send), and never makes it writable to do so: a writable variable
/// answers the boards' requests from the cache, and a request handled while a
/// write held it writable would be. It sends the value as ordinary data, which
/// the router caches and delivers end to end like any variable write, with the
/// variable read-only throughout. The primary's variable is always writable
/// and is written normally.
pub(crate) fn publish_flight_state(
    router: &Router,
    packet: Packet,
) -> sedsnet::TelemetryResult<()> {
    if crate::rrls::is_rrls() {
        // Its Aborted value only: no other FLIGHT_STATE ever leaves an RRLS
        // (a post-Abort Idle would undo the Abort on the boards).
        if packet.payload() != [NetworkFlightState::Aborted as u8] {
            return Err(sedsnet::TelemetryError::PermissionDenied);
        }
        return router.tx(packet);
    }
    router.set_network_variable(packet)
}
pub(super) fn set_flight_state_at(router: &Router, state: u8, stamp: Stamp) -> Result<()> {
    let request = crate::qualification_requests::Request::begin("set_flight_state");
    let packet = flight_state_wire_packet(network_phase(state)?, stamp)?;
    let timestamp = packet.timestamp();
    {
        let mut guard = store()
            .lock()
            .expect("network-variable store lock poisoned");
        let mut next = guard.values;
        next.flight_state = state;
        next.flight_state_stamp = timestamp;
        next.flight_state_epoch = stamp.epoch;
        #[cfg(test)]
        if crate::runtime_mode::is_test_fire() {
            crate::telemetry_task::flight_state_timeline::event(
                router,
                "durable_commit_start",
                state,
                Some(packet.packet_id()),
                Some(timestamp),
                None,
            );
        }
        #[cfg(test)]
        if crate::runtime_mode::is_test_fire() {
            crate::recovery_pending_probe::before_state_commit(state);
        }
        let committed = guard.commit_flight_state(next);
        #[cfg(test)]
        if crate::runtime_mode::is_test_fire() {
            crate::telemetry_task::flight_state_timeline::event(
                router,
                "durable_commit_end",
                state,
                Some(packet.packet_id()),
                Some(timestamp),
                Some(committed.is_ok()),
            );
        }
        committed?;
    }
    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        crate::telemetry_task::flight_state_timeline::event(
            router,
            "sdk_submit_start",
            state,
            Some(packet.packet_id()),
            Some(timestamp),
            None,
        );
    }
    #[cfg(test)]
    let submitted_packet_id = packet.packet_id();
    let submitted = request.submit_with(router, packet, publish_flight_state);
    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        crate::telemetry_task::flight_state_timeline::detail(
            router,
            "sdk_submit_end",
            state,
            Some(submitted_packet_id),
            Some(timestamp),
            Some(submitted.is_ok()),
            Some(format!("{submitted:?}")),
        );
    }
    submitted?;
    Ok(())
}
/// This station's own Aborted FLIGHT_STATE, handed to the SDK before it is
/// saved (`record_aborted`): RF and PB take an Abort only from it, and it
/// never waits for a disk. An RRLS in takeover must not depend on network UTC
/// (fullnet C-fix2): its Abort is stamped like every other control
/// (system_clock::control_packet_stamp), network UTC with its epoch when
/// present and the station's wall clock otherwise. Boards take an Abort
/// whatever its stamp.
pub(crate) fn publish_aborted(router: &Router) -> Result<Packet> {
    let stamp = if crate::rrls::is_rrls() {
        crate::system_clock::control_packet_stamp(router)
    } else {
        control_stamp(router)?
    };
    let request = crate::qualification_requests::Request::begin("set_flight_state");
    let packet = flight_state_wire_packet(NetworkFlightState::Aborted, stamp)?;
    request.submit_with(router, packet.clone(), publish_flight_state)?;
    Ok(packet)
}
/// Save a published Aborted FLIGHT_STATE, unless this station has written a
/// newer one since.
pub(crate) fn record_aborted(router: &Router, packet: &Packet) -> Result<()> {
    let mut guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    if router
        .own_network_variable(ty)
        .is_some_and(|own| own.packet_id() != packet.packet_id())
    {
        return Ok(());
    }
    let mut next = guard.values;
    next.flight_state = NetworkFlightState::Aborted as u8;
    next.flight_state_stamp = packet.timestamp();
    next.flight_state_epoch = packet.time_epoch();
    guard.commit_flight_state(next)
}
/// FLIGHT_STATE is an ordered end-to-end stream: a write waits until every
/// owner has acknowledged the one before it, and when that earlier write runs
/// out of retries on one owner the SDK retires the stream and drops every
/// newer write queued behind it, unsent. GB and DAQ take an Abort only from
/// FLIGHT_STATE, so an Abort queued behind an Idle that RF never acknowledged
/// never reached them. `exhausted_heads` are the FLIGHT_STATE writes that
/// were being sent when the stream gave up. If the latest value is not one of
/// them and is no longer pending, it was dropped: send it again, read now so
/// a later Reset or Idle still wins. The copy keeps the original stamp (and
/// the durable record is untouched) but needs a fresh identity, since the
/// SDK will not resend a retired packet ID. Launch is left to its own
/// admission, which owns its exact packet. Returns whether it was re-sent.
pub(crate) fn resend_dropped_flight_state(
    router: &Router,
    exhausted_heads: &[u64],
) -> Result<bool> {
    if exhausted_heads.is_empty() {
        return Ok(false);
    }
    resend_latest_flight_state(router, exhausted_heads, |_| true)
}
/// FLIGHT_STATE writes made in quick succession (an operator stepping the
/// phase, Launch then the rewind to Idle after a test fire) can reach the
/// fill-CAN boards only in part: the gateway relays the burst onto CAN and
/// the latest write was seen lost there (firmware sim, 2026-11-24: GB applied
/// all eight writes, VB and DAQ two, and stayed in Fill while the station was
/// Idle, so the DAQ never served its launch file). Once the writes have been
/// quiet for this long, the station's own latest value is sent once more
/// (same stamp, fresh identity; boards re-apply the same value), so every
/// board ends on it.
///
/// The quiet period is network time, the clock the router runs on: wall time
/// on a station, the simulator's model clock (or its divided wall time) in a
/// firmware simulation. Renode runs about eight times slower than wall time,
/// so 3 s of wall time there was under 400 ms of network time: the re-send
/// went out inside every full-bay managed-variable round and, whenever the
/// round's own ACKs were not all back by then, held it past its 500 ms bound
/// waiting for the copy's ACK (board qualification, 2026-12-06).
pub(crate) const FLIGHT_STATE_SETTLE: std::time::Duration = std::time::Duration::from_secs(3);
pub(super) struct Settle {
    /// When the latest FLIGHT_STATE write went on the wire, in network time.
    pub(super) last_write: Option<crate::ValidationInstant>,
    /// The packet id of the latest value already re-sent (or found not to need it).
    pub(super) settled_packet: Option<u64>,
    /// The write instant that was settled: the 1 ms tick looks no further until a new write.
    pub(super) settled_write: Option<crate::ValidationInstant>,
    /// While an older write is still pending in the router, look again only after this.
    pub(super) next_check: Option<std::time::Instant>,
}
pub(super) static SETTLE: Mutex<Settle> = Mutex::new(Settle {
    last_write: None,
    settled_packet: None,
    settled_write: None,
    next_check: None,
});
/// A FLIGHT_STATE write whose settle re-send has not been decided yet.
#[cfg(test)]
pub(crate) fn flight_state_settle_outstanding() -> bool {
    let settle = SETTLE.lock().unwrap();
    settle.last_write.is_some() && settle.settled_write != settle.last_write
}
/// Whether the latest FLIGHT_STATE write `latest_id` is due its settle re-send.
/// `quiet_ms`: network time since the last write (None: no write yet).
pub(crate) fn settle_resend_due(
    quiet_ms: Option<u64>,
    latest_id: Option<u64>,
    settled: Option<u64>,
) -> bool {
    match (quiet_ms, latest_id) {
        (Some(quiet_ms), Some(id)) => {
            u128::from(quiet_ms) >= FLIGHT_STATE_SETTLE.as_millis() && settled != Some(id)
        }
        _ => false,
    }
}
/// Network time since a FLIGHT_STATE write (see FLIGHT_STATE_SETTLE).
pub(super) fn quiet_ms(last_write: Option<crate::ValidationInstant>) -> Option<u64> {
    last_write.map(crate::network_elapsed_ms)
}
/// Periodic (station task tick): re-send the station's latest FLIGHT_STATE
/// once after a burst of writes went quiet. Launch is never re-sent here (its
/// admission owns its exact packet); a write still pending in the router is
/// left to its own retries and checked again on a later tick.
pub(crate) fn resend_settled_flight_state(router: &Router) -> Result<bool> {
    if crate::rrls::is_rrls() {
        return Ok(false);
    }
    let (last_write, settled) = {
        let settle = SETTLE.lock().unwrap();
        // Settled first: the network clock is read only while a write is
        // outstanding, not on every tick.
        if settle.last_write.is_none()
            || settle.settled_write == settle.last_write
            || settle
                .next_check
                .is_some_and(|at| std::time::Instant::now() < at)
        {
            return Ok(false);
        }
        (settle.last_write, settle.settled_packet)
    };
    let quiet = quiet_ms(last_write);
    if quiet.is_none_or(|ms| u128::from(ms) < FLIGHT_STATE_SETTLE.as_millis()) {
        return Ok(false);
    }
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    let latest = router.own_network_variable(ty).map(|p| p.packet_id());
    if !settle_resend_due(quiet, latest, settled) {
        SETTLE.lock().unwrap().settled_write = last_write;
        return Ok(false);
    }
    if router
        .export_reliable_pending_stats()
        .iter()
        .any(|row| row.data_type == ty)
    {
        SETTLE.lock().unwrap().next_check =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        return Ok(false);
    }
    let sent =
        resend_latest_flight_state(router, &[], |value| value != NetworkFlightState::Launch)?;
    // The copy (when sent) or the unchanged latest value is settled: no loop
    // (the copy's own build moved last_write; that instant counts as settled).
    let mut settle = SETTLE.lock().unwrap();
    settle.settled_packet = router.own_network_variable(ty).map(|p| p.packet_id());
    settle.settled_write = settle.last_write;
    drop(settle);
    if sent {
        log::info!("FLIGHT_STATE: re-sent the latest value after the writes settled");
    }
    Ok(sent)
}
/// An operator Abort held because the AV bay had no route: once it has one,
/// send the retained Aborted FLIGHT_STATE again. The one written with the
/// Abort reached only the boards the station knew then (PB, which takes an
/// Abort only from FLIGHT_STATE, was not among them after a long radio
/// outage). Same stamp, fresh identity; skipped while a FLIGHT_STATE write is
/// pending or the latest value is not Aborted. Returns whether it was sent.
pub(crate) fn resend_aborted_flight_state(router: &Router) -> Result<bool> {
    resend_latest_flight_state(router, &[], |value| value == NetworkFlightState::Aborted)
}
/// The one Aborted FLIGHT_STATE follow-up of an operator Abort
/// (manual_abort_resend `once_per_board`): sent also once PILOT is open,
/// where every other Aborted re-send stops (PB takes an Abort only from
/// FLIGHT_STATE; Rylan: "a manual abort should always go through").
pub(crate) fn resend_operator_aborted_flight_state(router: &Router) -> Result<bool> {
    resend_latest_flight_state_after_pilot(
        router,
        &[],
        |value| value == NetworkFlightState::Aborted,
        true,
    )
}
pub(super) fn resend_latest_flight_state(
    router: &Router,
    exhausted_heads: &[u64],
    wanted: impl Fn(NetworkFlightState) -> bool,
) -> Result<bool> {
    resend_latest_flight_state_after_pilot(router, exhausted_heads, wanted, false)
}
fn resend_latest_flight_state_after_pilot(
    router: &Router,
    exhausted_heads: &[u64],
    wanted: impl Fn(NetworkFlightState) -> bool,
    operator: bool,
) -> Result<bool> {
    let ty = crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE);
    // This station's own last write, not the newest cached FLIGHT_STATE: the
    // flight computer re-publishes its state report through the flight, and
    // a report cached after the Aborted write made this skip every re-send
    // (PB, which takes an Abort only from FLIGHT_STATE, never got it again).
    let Some(latest) = router.own_network_variable(ty) else {
        return Ok(false);
    };
    if latest.payload() == [7]
        || exhausted_heads.contains(&latest.packet_id())
        || router
            .export_reliable_pending_stats()
            .iter()
            .any(|row| row.data_type == ty)
    {
        return Ok(false);
    }
    let Some(value) = latest
        .payload()
        .first()
        .copied()
        .and_then(NetworkFlightState::from_u8)
        .filter(|value| latest.payload().len() == 1 && wanted(*value))
        // PILOT is open: an Aborted value is not sent again (abort_after_pilot),
        // except an operator Abort's one follow-up.
        .filter(|value| {
            *value != NetworkFlightState::Aborted || operator || !crate::abort_after_pilot::ended()
        })
    else {
        return Ok(false);
    };
    // Its original stamp and epoch: the router stamped the epoch on the copy
    // it cached when the value was written.
    let again = flight_state_wire_packet(value, Stamp::of(&latest))?;
    publish_flight_state(router, again)?;
    Ok(true)
}
/// Pure launch preparation. No desired state, file, managed cache or SDK owner
/// is changed until the caller wins its original Stop/board admission boundary.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct PreparedLaunchState {
    pub(crate) packet: Packet,
    pub(super) expected: (u8, u64),
}
pub(crate) fn prepare_launch_state(router: &Router) -> Result<PreparedLaunchState> {
    // Noted on the wire only once the SDK admits it (`note_admitted_launch`):
    // a refused Launch publishes nothing.
    let packet = build_flight_state_packet(NetworkFlightState::Launch, control_stamp(router)?)?;
    let guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    Ok(PreparedLaunchState {
        packet,
        expected: (guard.values.flight_state, guard.values.flight_state_stamp),
    })
}
/// The SDK owns the prepared FLIGHT_STATE Launch.
pub(crate) fn note_admitted_launch() {
    note_flight_state_wire(NetworkFlightState::Launch);
}
/// The FLIGHT_STATE in the network-variable file, as a restart reads it.
#[cfg(test)]
pub(crate) fn flight_state_on_disk_for_test() -> Option<u8> {
    let path = store()
        .lock()
        .expect("network-variable store lock poisoned")
        .path
        .clone();
    read_persisted(&path).map(|values| values.flight_state)
}
/// When this process last put a FLIGHT_STATE write on the wire.
#[cfg(test)]
pub(crate) fn last_flight_state_wire_for_test() -> Option<std::time::Instant> {
    SETTLE
        .lock()
        .unwrap()
        .last_write
        .map(|at| at.wall.into_std())
}
/// Post-admission CAS. Never overwrite a later reset/Abort desired revision.
/// No packet is submitted here: its EXACT original packet already owns SDK work.
/// Why an admitted Launch's FLIGHT_STATE was not saved.
#[derive(Debug)]
pub(crate) enum AdmittedLaunchCommitError {
    /// Another writer changed FLIGHT_STATE since preparation (an Abort's
    /// Aborted among them): Launch must not be published over it.
    Changed(anyhow::Error),
    /// The value is current but the file could not be written.
    NotSaved(anyhow::Error),
}
impl std::fmt::Display for AdmittedLaunchCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed(e) | Self::NotSaved(e) => write!(f, "{e:#}"),
        }
    }
}
pub(crate) fn commit_admitted_launch(
    prepared: &PreparedLaunchState,
) -> std::result::Result<(), AdmittedLaunchCommitError> {
    let mut guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    if guard.durable
        && guard.values.flight_state == 7
        && guard.values.flight_state_stamp == prepared.packet.timestamp()
    {
        // The real SDK managed callback may have durably consumed this exact
        // admitted packet first. Do not rewrite, enqueue, or freshen its stamp.
        return Ok(());
    }
    if (guard.values.flight_state, guard.values.flight_state_stamp) != prepared.expected {
        return Err(AdmittedLaunchCommitError::Changed(anyhow::anyhow!(
            "Desired flight state changed after launch preparation; admitted launch is uncertain, explicit recovery required"
        )));
    }
    let mut next = guard.values;
    next.flight_state = 7;
    next.flight_state_stamp = prepared.packet.timestamp();
    next.flight_state_epoch = prepared.packet.time_epoch();
    guard
        .commit_flight_state(next)
        .map_err(AdmittedLaunchCommitError::NotSaved)
}
/// Coordinator-only staging: disk IO is outside DISPATCH/Stop/SDK locks.
/// The owner must subsequently admit this EXACT packet under its original
/// Stop fence and require fresh actual board readbacks before reopening.
pub(crate) fn operator_phase_packet(router: &Router, phase: u8) -> Result<Packet> {
    anyhow::ensure!(
        matches!(
            crate::types::u8_to_flight_state(phase),
            Some(
                crate::types::FlightState::Startup
                    | crate::types::FlightState::Idle
                    | crate::types::FlightState::PreFill
                    | crate::types::FlightState::FillTest
                    | crate::types::FlightState::NitrogenFill
                    | crate::types::FlightState::NitrousFill
                    | crate::types::FlightState::Armed
            )
        ),
        "Operator phase cannot enter Fire or flight"
    );
    flight_state_wire_packet(network_phase(phase)?, control_stamp(router)?)
}
pub(crate) fn prepare_verified_recovery_startup(router: &Router) -> Result<Packet> {
    let stamp = control_stamp(router)?;
    let packet = flight_state_wire_packet(NetworkFlightState::Startup, stamp)?;
    let mut guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    let mut next = guard.values;
    next.flight_state = 0;
    next.flight_state_stamp = packet.timestamp();
    next.flight_state_epoch = stamp.epoch;
    guard.commit_flight_state(next)?;
    Ok(packet)
}
pub(super) fn retained_non_launch_packet() -> Result<Option<Packet>> {
    let guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    // Unknown-origin defaults and legacy records are history, not a newly
    // observed authority state. Keep them on disk without publishing UTC zero
    // or minting a fresh operator intent during bootstrap/route refresh.
    if let Some(identity) = guard.automatic_idle {
        // Only the SDK owns this live exact original. Never replace it by the
        // older durable Startup seed, or manufacture a retained auto revision.
        let identity = identity.original();
        let _ = (identity.packet_id, identity.timestamp, identity.generation);
        return Ok(None);
    }
    if guard.values.flight_state == 7 || guard.values.flight_state_stamp == 0 {
        return Ok(None);
    }
    Ok(Some(flight_state_packet(guard.values)?))
}
pub(super) fn flight_state_packet(values: PersistentVariables) -> Result<Packet> {
    // Reconnect must not make a retained Abort newer than a recovery cutoff.
    flight_state_wire_packet(
        network_phase(values.flight_state)?,
        Stamp::new(values.flight_state_epoch, values.flight_state_stamp as i64),
    )
}
