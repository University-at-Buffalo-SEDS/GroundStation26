//! Network outputs: confirmation, readback, reconcile/republish and the underglow/buzzer toggles.

use super::*;

/// The two cosmetic SEDSnet network variables. Neither has an owner board:
/// the GS owns writing them and confirmation comes from the network value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkOutput {
    Underglow,
    FlightBuzzer,
}
impl NetworkOutput {
    pub(super) const ALL: [Self; 2] = [Self::Underglow, Self::FlightBuzzer];
    pub(super) fn index(self) -> usize {
        self as usize
    }
    pub(super) fn data_type(self) -> &'static str {
        match self {
            Self::Underglow => UNDERGLOW_TYPE,
            Self::FlightBuzzer => FLIGHT_BUZZER_TYPE,
        }
    }
    pub(super) fn endpoint(self) -> &'static str {
        match self {
            Self::Underglow => "AV_BAY_UNDERGLOW_OWNER",
            Self::FlightBuzzer => "FLIGHT_CONTROLLER",
        }
    }
    /// Whether the owner board's end-to-end acknowledgement of this station's
    /// write means the board applied it. Underglow: RF, PB and FC apply every
    /// well-formed write before acknowledging it (av_bay_underglow.c
    /// apply_underglow), and this station's own writes carry its own sender
    /// and rising timestamps, so the SDK's same-sender ordering never drops
    /// one. Buzzer: no. The FC acknowledges a write older than the last value
    /// it applied from any sender without applying it (flight_buzzer.c
    /// apply_buzzer, stale_updates), so only a real readback confirms it.
    pub(super) fn ack_is_readback(self) -> bool {
        matches!(self, Self::Underglow)
    }
    pub(super) fn requested(self) -> bool {
        match self {
            Self::Underglow => underglow_enabled(),
            Self::FlightBuzzer => flight_buzzer_enabled(),
        }
    }
    pub(super) fn commit_requested(self, enabled: bool) -> Result<()> {
        let mut guard = store()
            .lock()
            .expect("network-variable store lock poisoned");
        let mut next = guard.values;
        match self {
            Self::Underglow => next.av_bay_underglow = enabled,
            Self::FlightBuzzer => next.flight_buzzer = enabled,
        }
        guard.commit(next)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetworkOutputView {
    /// Stored GS request; republished until the network carries it.
    pub(crate) requested: bool,
    /// The latest network value, only when it matches a fresh request.
    pub(crate) confirmed: Option<bool>,
    /// True once any network value for the variable has been seen.
    pub(crate) readback_seen: bool,
}
pub(super) static NETWORK_CONFIRMATION: Mutex<[network_confirmation::Confirmation; 2]> =
    Mutex::new([network_confirmation::Confirmation::DEFAULT; 2]);
pub(super) static NETWORK_RECONCILE_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(super) fn network_confirmation()
-> std::sync::MutexGuard<'static, [network_confirmation::Confirmation; 2]> {
    NETWORK_CONFIRMATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
#[cfg(test)]
pub(super) static NETWORK_TEST_CLOCK: Mutex<Option<fn() -> std::time::Instant>> = Mutex::new(None);
/// Model-time tests drive retry horizons faster than wall time.
#[cfg(test)]
pub(crate) fn set_network_test_clock(clock: fn() -> std::time::Instant) {
    *NETWORK_TEST_CLOCK.lock().unwrap() = Some(clock);
}
pub(super) fn network_now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(clock) = *NETWORK_TEST_CLOCK.lock().unwrap() {
        return clock();
    }
    std::time::Instant::now()
}
pub(crate) fn network_output_view(output: NetworkOutput) -> NetworkOutputView {
    let requested = output.requested();
    let confirmation = network_confirmation();
    let entry = &confirmation[output.index()];
    NetworkOutputView {
        requested,
        confirmed: entry.shown(requested),
        readback_seen: entry.readback_seen(),
    }
}
/// Record an inbound network update of a cosmetic variable, from any sender
/// (a board, a relay or another station). This is the variable's readback.
pub(super) fn record_network_value(output: NetworkOutput, packet: &Packet) {
    crate::primary_mirror::relayed_outputs::observe_inbound(packet);
    let Some(&byte) = packet.payload().first() else {
        return;
    };
    record_readback(output, byte != 0);
}
pub(super) fn record_readback(output: NetworkOutput, value: bool) {
    let requested = output.requested();
    network_confirmation()[output.index()].network_value(value, requested, network_now());
    NETWORK_RECONCILE_ARMED.store(true, Ordering::Release);
    NETWORK_VALUE_CHANGED.store(true, Ordering::Release);
}
/// The FC's own report of the cosmetic outputs it applied, in BOARD_HEALTH
/// word 14 (sent every 5 s, one-way, so a lost end-to-end ACK no longer hides
/// a delivered write). Word 14 is the UART-drop counter on other boards
/// (word 1 flag 8), which the FC never sets; the FC marks its own use with
/// the tag in bits 16..31. Bits: 0 underglow on, 1 buzzer on, 2 the underglow
/// value came from a network write this boot, 3 likewise for the buzzer.
/// FC 13de2ca does not send it yet (proposed FC change); until it does,
/// nothing here fires.
pub(crate) const FC_OUTPUTS_TAG: u32 = 0x4F55;
/// [underglow, buzzer]: the value the FC reports it applied from a network
/// write, if it reports one.
pub(crate) fn fc_outputs_from_health(words: &[u32]) -> [Option<bool>; 2] {
    let tagged = words.len() == 24 && words[1] & 8 == 0 && words[14] >> 16 == FC_OUTPUTS_TAG;
    let word = if tagged { words[14] } else { 0 };
    let read =
        |value: u32, applied: u32| (tagged && word & applied != 0).then_some(word & value != 0);
    [read(1, 4), read(2, 8)]
}
/// An FC BOARD_HEALTH report: its applied output values are the variables'
/// readback, like an inbound network value.
pub(crate) fn observe_fc_health_outputs(words: &[u32]) {
    for (output, value) in NetworkOutput::ALL
        .into_iter()
        .zip(fc_outputs_from_health(words))
    {
        if let Some(value) = value {
            crate::primary_mirror::relayed_outputs::observe_readback(output.index(), value);
            record_readback(output, value);
        }
    }
}
/// Set when an inbound value changed what the controls show, so the next
/// reconcile pass refreshes the action policy even with nothing to publish.
pub(super) static NETWORK_VALUE_CHANGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Publish the stored request and start tracking its network delivery.
/// `fresh` marks a new request, which starts a new freshness epoch and earns
/// one immediate republish on loss.
pub(super) fn publish_network_output(
    request: &crate::qualification_requests::Request,
    router: &Router,
    output: NetworkOutput,
    fresh: bool,
    reports: u64,
) -> Result<()> {
    if fresh {
        REPUBLISH_BACKOFF.lock().unwrap()[output.index()].reset();
    }
    let value = output.requested();
    let packet = network_output_packet(router, output, value)?;
    let id = packet.packet_id();
    let result = request.submit(router, packet);
    let now = network_now();
    let mut confirmation = network_confirmation();
    match &result {
        Ok(()) => confirmation[output.index()].published(id, value, now, fresh),
        Err(_) => confirmation[output.index()].publish_failed(now, reports, fresh),
    }
    NETWORK_RECONCILE_ARMED.store(true, Ordering::Release);
    result
}
/// Automatic republishes of one unconfirmed variable: 10 s, then 20 s, then
/// at most 30 s apart while the owner stays unreachable (bench S5=10: each
/// republish exhausted its ordered retries, 90 frames per variable in 75 s).
/// An operator request publishes at once and starts over, as does a
/// confirmation.
#[derive(Clone, Copy, Default)]
pub(crate) struct RepublishBackoff {
    pub(super) republishes: u32,
    pub(super) last: Option<std::time::Instant>,
}
impl RepublishBackoff {
    pub(super) fn wait(&self) -> std::time::Duration {
        let step = network_confirmation::REPUBLISH_GAP;
        match self.republishes {
            0 => std::time::Duration::ZERO,
            n => step.saturating_mul(n.min(3)),
        }
    }
    pub(crate) fn due(&self, now: std::time::Instant) -> bool {
        self.last
            .is_none_or(|last| now.saturating_duration_since(last) >= self.wait())
    }
    pub(crate) fn republished(&mut self, now: std::time::Instant) {
        self.republishes = self.republishes.saturating_add(1);
        self.last = Some(now);
    }
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}
pub(super) static REPUBLISH_BACKOFF: Mutex<[RepublishBackoff; 2]> = Mutex::new(
    [RepublishBackoff {
        republishes: 0,
        last: None,
    }; 2],
);
/// Poll the SDK reliable rows for in-flight cosmetic variables and republish
/// the stored request when the network has not confirmed it. `network_reports`
/// counts packets heard from the network for each variable (any board; it
/// only paces retries and never gates confirmation). `claim` must return a
/// dispatch claim (held for the publish) or None when publication is closed.
pub(crate) fn reconcile_network_outputs<C>(
    router: &Router,
    network_reports: [u64; 2],
    claim: impl Fn() -> Option<C>,
) -> bool {
    let mut changed = NETWORK_VALUE_CHANGED.swap(false, Ordering::AcqRel);
    if !NETWORK_RECONCILE_ARMED.load(Ordering::Acquire) {
        return changed;
    }
    let tuning = sedsnet::config::runtime_tuning_config();
    let retransmit = std::time::Duration::from_millis(u64::from(tuning.reliable_retransmit_ms));
    let max_retries = tuning.reliable_max_retries;
    let now = network_now();
    let rows = {
        let confirmation = network_confirmation();
        confirmation
            .iter()
            .any(|c| c.inflight_id().is_some())
            .then(|| router.export_reliable_pending_stats())
    };
    let mut republish = Vec::new();
    {
        let mut confirmation = network_confirmation();
        for output in NetworkOutput::ALL {
            let entry = &mut confirmation[output.index()];
            let reports = network_reports[output.index()];
            let step = match (entry.inflight_id(), rows.as_ref()) {
                (Some(id), Some(rows)) => {
                    let row = rows
                        .iter()
                        .find(|row| row.packet_id == id)
                        .map(|row| row.retries);
                    let queued = row.is_none()
                        && router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                            output.data_type(),
                        ));
                    entry.observe(
                        row,
                        queued,
                        now,
                        reports,
                        retransmit,
                        max_retries,
                        output.ack_is_readback(),
                    )
                }
                _ => entry.network_report(now, reports),
            };
            match step {
                network_confirmation::Step::Idle => {}
                network_confirmation::Step::Changed => changed = true,
                network_confirmation::Step::Republish => {
                    changed = true;
                    republish.push(output);
                }
            }
        }
        let mut backoff = REPUBLISH_BACKOFF.lock().unwrap();
        for output in NetworkOutput::ALL {
            if !confirmation[output.index()].needs_attention() {
                backoff[output.index()].reset();
            }
        }
        if !confirmation.iter().any(|c| c.needs_attention()) {
            NETWORK_RECONCILE_ARMED.store(false, Ordering::Release);
        }
    }
    for output in republish {
        let reports = network_reports[output.index()];
        {
            let mut backoff = REPUBLISH_BACKOFF.lock().unwrap();
            if !backoff[output.index()].due(now) {
                // Not yet: wait for more network traffic and the gap again.
                network_confirmation()[output.index()].publish_failed(now, reports, false);
                continue;
            }
            backoff[output.index()].republished(now);
        }
        let Some(_claim) = claim() else {
            network_confirmation()[output.index()].publish_failed(now, reports, false);
            continue;
        };
        let request = crate::qualification_requests::Request::begin("republish_unconfirmed");
        if let Err(error) = publish_network_output(&request, router, output, false, reports) {
            log::warn!("republish of unconfirmed {output:?} failed: {error}");
        }
    }
    changed
}
/// Production cadence wrapper: primary role (or an RRLS holding a takeover of
/// the AV bay) only, polled at most every 10 ms.
pub(crate) fn reconcile_network_outputs_for_state(
    state: &crate::state::AppState,
    router: &Router,
) -> bool {
    static NEXT_POLL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if (crate::rrls::is_rrls() && !crate::rrls::takeover_active())
        || !(NETWORK_RECONCILE_ARMED.load(Ordering::Acquire)
            || NETWORK_VALUE_CHANGED.load(Ordering::Acquire))
    {
        return false;
    }
    let now = std::time::Instant::now();
    {
        let mut next = NEXT_POLL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if next.is_some_and(|next| now < next) {
            return false;
        }
        *next = Some(now + std::time::Duration::from_millis(10));
    }
    // Any board heard from counts as network traffic; no owner board.
    let heard: u64 = state
        .board_status
        .lock()
        .unwrap()
        .values()
        .map(|status| status.packet_count)
        .fold(0, u64::saturating_add);
    reconcile_network_outputs(router, [heard; 2], || {
        crate::gse::capture_operator_origin(state)
            .and_then(|generation| crate::gse::claim_operator_dispatch(state, generation))
    })
}
pub(super) fn set_network_output(
    router: &Router,
    output: NetworkOutput,
    enabled: bool,
    name: &'static str,
) -> Result<()> {
    let request = crate::qualification_requests::Request::begin(name);
    output.commit_requested(enabled)?;
    publish_network_output(&request, router, output, true, 0)
}
/// Toggle acts on the latest network value. Pressing again while the same
/// value is still being delivered keeps that delivery instead of flipping.
pub(super) fn toggle_network_output(
    router: &Router,
    output: NetworkOutput,
    name: &'static str,
) -> Result<bool> {
    let requested = output.requested();
    let (target, delivering) = {
        let confirmation = network_confirmation();
        let entry = &confirmation[output.index()];
        let target = entry.toggle_target(requested);
        (target, entry.delivering(target))
    };
    if !(delivering && target == requested) {
        set_network_output(router, output, target, name)?;
    }
    Ok(target)
}
pub fn toggle_underglow(router: &Router) -> Result<bool> {
    toggle_network_output(router, NetworkOutput::Underglow, "set_underglow")
}
pub fn set_underglow(router: &Router, enabled: bool) -> Result<()> {
    set_network_output(router, NetworkOutput::Underglow, enabled, "set_underglow")
}
#[allow(dead_code)] // Used by the optional direct-command compatibility path.
pub fn toggle_flight_buzzer(router: &Router) -> Result<bool> {
    toggle_network_output(router, NetworkOutput::FlightBuzzer, "set_flight_buzzer")
}
pub fn set_flight_buzzer(router: &Router, enabled: bool) -> Result<()> {
    set_network_output(
        router,
        NetworkOutput::FlightBuzzer,
        enabled,
        "set_flight_buzzer",
    )
}
