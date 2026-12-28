//! Ordinary service balance and the priority wire backlog.

use super::*;

/// Bounded completed-byte service history; never an airtime allowance.
#[derive(Default)]
pub(super) struct OrdinaryServiceBalance {
    pub(super) bytes: i32,
}
impl OrdinaryServiceBalance {
    pub(super) fn observe(&mut self, mesh: crate::comms::OrdinaryLaneState) {
        // An empty accepted SDK channel is not Router-idle proof: a canonical
        // cursor may still own the next fragment. Only the explicit Mesh owner
        // inventory proves a genuinely empty opposite lane here.
        if mesh == crate::comms::OrdinaryLaneState::Empty {
            self.bytes = 0;
        }
    }
    pub(super) fn allow_mesh(&self, sdk_ready: bool) -> bool {
        !sdk_ready || self.bytes > 0
    }
    pub(super) fn adjust(&mut self, charge: usize, sdk: bool) {
        let limit = i32::try_from(crate::comms::MAX_ORDINARY_SERVICE_CHARGE).unwrap_or(i32::MAX);
        let cost = i32::try_from(charge).unwrap_or(i32::MAX);
        self.bytes = if sdk {
            self.bytes.saturating_add(cost)
        } else {
            self.bytes.saturating_sub(cost)
        }
        .clamp(-limit, limit);
    }
    pub(super) fn sdk_complete(&mut self, charge: usize, mesh: crate::comms::OrdinaryLaneState) {
        // A handshake/refusal/partial owner is retained, not an empty lane.
        // Do not bank extra service while that lane cannot compete.
        if mesh == crate::comms::OrdinaryLaneState::Ready && charge > 0 {
            self.adjust(charge, true);
        }
    }
    pub(super) fn mesh_complete(&mut self, charge: usize, sdk_ready: bool) {
        if sdk_ready && charge > 0 {
            self.adjust(charge, false);
        }
    }
}
const _: () = assert!(std::mem::size_of::<OrdinaryServiceBalance>() == 4);
pub(super) type PriorityBacklog = BTreeMap<u8, VecDeque<Vec<u8>>>;
/// Selection fairness state, restored when a selected frame is put back
/// (including the heartbeat's once-a-second turn ahead of receipts).
pub(super) type SelectionState = (usize, bool, usize, usize, Option<TxDeadline>);
pub(super) fn backlog_push(
    backlog: &mut PriorityBacklog,
    priority: u8,
    payload: Vec<u8>,
    front: bool,
) {
    let queue = backlog.entry(priority).or_default();
    if front {
        queue.push_front(payload);
    } else {
        queue.push_back(payload);
    }
}
// Discovery and variable refreshes use priorities 254/255. Reserve one turn
// after 1 KiB of control traffic for queued application traffic; otherwise a
// continuous control backlog can outlive an ordered command's retry window.
pub(super) const MAX_CONTROL_BYTES: usize = 1024;
pub(super) fn backlog_pop(
    backlog: &mut PriorityBacklog,
    control_bytes: &mut usize,
) -> Option<(u8, Vec<u8>)> {
    let highest = backlog.last_key_value().map(|(priority, _)| *priority)?;
    let priority = if *control_bytes >= MAX_CONTROL_BYTES {
        backlog
            .range(..254)
            .next_back()
            .map(|(priority, _)| *priority)
            .unwrap_or(highest)
    } else {
        highest
    };
    let queue = backlog.get_mut(&priority).expect("priority just selected");
    let payload = queue.pop_front();
    if priority >= 254 {
        *control_bytes = control_bytes.saturating_add(payload.as_ref().map_or(0, Vec::len));
    } else {
        *control_bytes = 0;
    }
    if queue.is_empty() {
        backlog.remove(&priority);
    }
    payload.map(|payload| (priority, payload))
}
// Stateful side-transport frames retain callback order. Self-contained control
// packets can bypass that stream: they neither install nor reference templates.
pub(super) struct WireBacklog {
    pub(super) ordered: VecDeque<(u8, Vec<u8>)>,
    pub(super) routing: VecDeque<(u8, Vec<u8>)>,
    pub(super) receipts: VecDeque<(u8, Vec<u8>)>,
    pub(super) application_bytes: usize,
    pub(super) ordered_metadata_next: bool,
    pub(super) priority_bytes: usize,
    pub(super) priorities: PriorityBacklog,
    pub(super) preserve_order: bool,
    pub(super) control_bytes: usize,
    /// Control bytes before ordinary frames get a turn.
    pub(super) control_burst: usize,
    /// When the station heartbeat last went ahead of receipts.
    pub(super) heartbeat_overtook: Option<TxDeadline>,
}
impl WireBacklog {
    pub(super) fn new(preserve_order: bool) -> Self {
        Self {
            ordered: VecDeque::new(),
            routing: VecDeque::new(),
            receipts: VecDeque::new(),
            application_bytes: 0,
            ordered_metadata_next: false,
            priority_bytes: 0,
            priorities: PriorityBacklog::new(),
            preserve_order,
            control_bytes: 0,
            control_burst: MAX_CONTROL_BYTES,
            heartbeat_overtook: None,
        }
    }
    pub(super) fn push(&mut self, priority: u8, payload: Vec<u8>, front: bool) {
        let priority = radio_transport_priority(priority, &payload);
        // These bytes come from the local router callback. SDT envelopes may
        // depend on earlier dictionary/chunk frames; canonical controls do not.
        let independent_control = priority >= 16
            && priority != 254
            && !sedsnet::side_peek::is_side_transport_frame(&payload);
        // Route advertisements and application controls both carry priority
        // 255. A FIFO in that band put a newly requested state change behind
        // seconds of startup advertisements. Preserve every accepted route
        // update, but service it separately from independent commands/ACKs.
        let routing = priority == 255
            && !sedsnet::side_peek::is_side_transport_frame(&payload)
            && serialize::peek_frame_info_unchecked(&payload)
                .is_ok_and(|info| sedsnet::discovery::is_discovery_type(info.envelope.ty));
        if self.preserve_order && is_delivery_receipt(&payload) {
            if front {
                self.receipts.push_front((priority, payload));
            } else {
                self.receipts.push_back((priority, payload));
            }
        } else if self.preserve_order && routing {
            if front {
                self.routing.push_front((priority, payload));
            } else {
                self.routing.push_back((priority, payload));
            }
        } else if self.preserve_order && !independent_control {
            if front {
                self.ordered.push_front((priority, payload));
            } else {
                self.ordered.push_back((priority, payload));
            }
        } else {
            backlog_push(&mut self.priorities, priority, payload, front);
        }
    }
    pub(super) fn prune_retired(
        &mut self,
        budget: &TxQueueBudget,
        activity: Option<&TransportTxActivity>,
    ) {
        let retain = |priority: u8, bytes: &[u8]| {
            let retired = budget
                .write_lease(bytes)
                .is_some_and(|lease| lease.discard_if_retired())
                || crate::abort_retirement::suppress_write(bytes)
                || budget.stale_time_sync(bytes);
            if retired {
                budget.complete(priority, bytes);
                if let Some(activity) = activity {
                    activity.complete_frame(bytes);
                }
            }
            !retired
        };
        self.ordered.retain(|(p, b)| retain(*p, b));
        self.routing.retain(|(p, b)| retain(*p, b));
        self.receipts.retain(|(p, b)| retain(*p, b));
        self.priorities.retain(|p, q| {
            q.retain(|b| retain(*p, b));
            !q.is_empty()
        });
    }

    pub(super) fn selection_state(&self) -> SelectionState {
        (
            self.application_bytes,
            self.ordered_metadata_next,
            self.priority_bytes,
            self.control_bytes,
            self.heartbeat_overtook,
        )
    }
    /// Recheck producer handoffs around transport service and batch selection.
    /// All rechecks share one drain allowance; an active producer cannot defer
    /// UART service indefinitely. An empty channel never waits for a sibling.
    pub(super) fn refill(
        &mut self,
        receiver: &mut mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
        remaining: &mut usize,
    ) -> bool {
        while *remaining > 0 {
            match receiver.try_recv() {
                Ok((priority, payload)) => {
                    *remaining -= 1;
                    self.push(priority, payload, false);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
        true
    }
    pub(super) fn restore_selection(&mut self, state: SelectionState) {
        (
            self.application_bytes,
            self.ordered_metadata_next,
            self.priority_bytes,
            self.control_bytes,
            self.heartbeat_overtook,
        ) = state;
    }
    pub(super) fn restore_selected(
        &mut self,
        state: SelectionState,
        first: (u8, Vec<u8>),
        second: Option<(u8, Vec<u8>)>,
    ) {
        self.restore_selection(state);
        if let Some((priority, payload)) = second {
            self.push(priority, payload, true);
        }
        self.push(first.0, first.1, true);
    }
    /// Apply ordinary selection/fairness first. Only a command that would be
    /// selected next anyway may join the already selected command.
    pub(super) fn batch_follower(
        &mut self,
        comms: &dyn CommsDevice,
        first: (u8, &[u8]),
    ) -> Option<(u8, Vec<u8>)> {
        let first_bytes = comms.command_batch_frame_len(first.0, first.1)?;
        self.batch_follower_after_bytes(comms, first_bytes)
    }
    pub(super) fn batch_follower_after_bytes(
        &mut self,
        comms: &dyn CommsDevice,
        first_bytes: usize,
    ) -> Option<(u8, Vec<u8>)> {
        let state = self.selection_state();
        let Some(second) = self.pop() else {
            self.restore_selection(state);
            return None;
        };
        let eligible = comms
            .command_batch_frame_len(second.0, &second.1)
            .is_some_and(|size| size + first_bytes <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES);
        if eligible {
            Some(second)
        } else {
            self.restore_selection(state);
            self.push(second.0, second.1, true);
            None
        }
    }
    /// Followers for a compact bundle that `first` opens: the frames this
    /// backlog would select next anyway, in its own priority order, while they
    /// share `first`'s pacing class and fit the bundle. The first frame that
    /// does not (an ABORT, a command, another class, or the size limit) is put
    /// back untouched and ends the bundle, so nothing more urgent is passed.
    pub(super) fn bundle_followers(
        &mut self,
        comms: &dyn CommsDevice,
        first: (u8, &[u8]),
    ) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let Some(mut bytes) = comms.bundle_frame_len(first.0, first.1, None) else {
            return out;
        };
        while out.len() + 1 < crate::comms::RADIO_BUNDLE_MAX_FRAMES {
            let state = self.selection_state();
            let Some(next) = self.pop() else {
                self.restore_selection(state);
                break;
            };
            match comms.bundle_frame_len(next.0, &next.1, Some(first)) {
                Some(len) if bytes + len <= crate::comms::RADIO_BUNDLE_MAX_BYTES => {
                    bytes += len;
                    out.push(next);
                }
                _ => {
                    self.restore_selection(state);
                    self.push(next.0, next.1, true);
                    break;
                }
            }
        }
        out
    }
    /// Finish an already selected pair in the same bounded UART packet. A
    /// receipt turn may move behind this one third command, then remains due.
    /// No waiting, extra byte allowance, or metadata-service bypass is granted.
    pub(super) fn batch_tail_follower_after_bytes(
        &mut self,
        comms: &dyn CommsDevice,
        first_bytes: usize,
    ) -> Option<(u8, Vec<u8>)> {
        if let Some(packet) = self.batch_follower_after_bytes(comms, first_bytes) {
            return Some(packet);
        }
        if !self.preserve_order
            || self.receipts.is_empty()
            || self.application_bytes < 256
            || (self.control_bytes >= self.control_burst
                && (!self.ordered.is_empty() || !self.routing.is_empty()))
        {
            return None;
        }
        let state = self.selection_state();
        let packet = backlog_pop(&mut self.priorities, &mut self.priority_bytes)?;
        let eligible = comms
            .command_batch_frame_len(packet.0, &packet.1)
            .and_then(|size| first_bytes.checked_add(size))
            .is_some_and(|total| total <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES);
        if !eligible {
            self.restore_selection(state);
            self.push(packet.0, packet.1, true);
            return None;
        }
        self.application_bytes = self.application_bytes.saturating_add(packet.1.len());
        self.control_bytes = self.control_bytes.saturating_add(packet.1.len());
        Some(packet)
    }
    pub(super) fn paid_budget_admission_allowed(&self, budget: Option<&TxQueueBudget>) -> bool {
        self.receipts.is_empty()
            && !self.priorities.iter().any(|(priority, queue)| {
                queue.iter().any(|bytes| {
                    *priority >= 254 || crate::comms::closes_radio_packet_batch(*priority, bytes)
                })
            })
            && budget.is_none_or(|b| b.pending_control.load(Ordering::Acquire) == 0)
    }
    pub(super) fn empty(&self) -> bool {
        self.ordered.is_empty()
            && self.routing.is_empty()
            && self.receipts.is_empty()
            && self.priorities.is_empty()
    }
    /// The owed settings turn never goes ahead of control: no pending
    /// control write and no queued application frame at command priority.
    /// Receipts are not counted: their stream is what starved the turn, and
    /// they wait at most one settings quantum per turn.
    pub(super) fn owed_settings_turn_allowed(&self, budget: Option<&TxQueueBudget>) -> bool {
        budget.is_none_or(|b| {
            !b.pending_commands
                .lock()
                .expect("pending radio commands poisoned")
                .iter()
                .any(|(_, bytes)| !is_delivery_receipt(bytes))
        }) && !self.priorities.iter().any(|(priority, queue)| {
            *priority >= 254 && queue.iter().any(|bytes| !is_delivery_receipt(bytes))
        })
    }
    pub(super) fn background_admission_allowed(&self, budget: Option<&TxQueueBudget>) -> bool {
        !self.has_eligible_critical()
            && budget.is_none_or(|b| b.pending_control.load(Ordering::Acquire) == 0)
    }

    pub(super) fn has_eligible_critical(&self) -> bool {
        !self.receipts.is_empty()
            || !self.routing.is_empty()
            || self.priorities.iter().any(|(priority, queue)| {
                queue.iter().any(|bytes| {
                    *priority >= 254 || crate::comms::closes_radio_packet_batch(*priority, bytes)
                })
            })
    }
    pub(super) fn pop_critical(&mut self) -> Option<(u8, Vec<u8>)> {
        // ABORT first: it is never held for an air turn, so a control the turn
        // gate holds at the head (a query waiting for the station's gap) must
        // not keep it queued (takeover fullnet: an ABORT waited 260 ms behind a
        // held BOARD_RECOVERY_REQUEST).
        if let Some(abort) = self.pop_first_matching(is_abort_frame) {
            self.control_bytes = self.control_bytes.saturating_add(abort.1.len());
            return Some(abort);
        }
        // The Abort's FLIGHT_STATE=15 follows it at once: nothing (a held
        // BOARD_RECOVERY_REQUEST, now Abort-critical during the readback) may
        // be written between them (clock-sync combo fullnets: FLIGHT_STATE=15
        // left 256-292 ms after the ABORT, behind a held query).
        if let Some(state) = self.pop_abort_flight_state() {
            self.control_bytes = self.control_bytes.saturating_add(state.1.len());
            return Some(state);
        }
        // Canonical controls are independent of the ordered SDT dictionaries.
        // Routine heartbeat/GPS/discovery must not hide one eligible loan.
        let application = self.priorities.iter().rev().find_map(|(priority, queue)| {
            queue
                .iter()
                .position(|bytes| crate::comms::closes_radio_packet_batch(*priority, bytes))
                .map(|index| (*priority, index))
        });
        let receipt = self.receipts.front().is_some_and(|(priority, bytes)| {
            crate::comms::closes_radio_packet_batch(*priority, bytes)
        });
        let packet = if let Some((priority, index)) =
            application.filter(|_| !receipt || self.application_bytes < 256)
        {
            let queue = self.priorities.get_mut(&priority).unwrap();
            let bytes = queue.remove(index).unwrap();
            if queue.is_empty() {
                self.priorities.remove(&priority);
            }
            self.application_bytes = self.application_bytes.saturating_add(bytes.len());
            Some((priority, bytes))
        } else if receipt {
            self.application_bytes = 0;
            self.receipts.pop_front()
        } else {
            None
        };
        if let Some((_, bytes)) = &packet {
            self.control_bytes = self.control_bytes.saturating_add(bytes.len());
        }
        packet
    }
    /// The Abort's FLIGHT_STATE=15 write, from whichever lane holds it.
    pub(super) fn pop_abort_flight_state(&mut self) -> Option<(u8, Vec<u8>)> {
        if let Some(state) = self.pop_first_matching(crate::comms::is_abort_flight_state) {
            return Some(state);
        }
        let index = self
            .ordered
            .iter()
            .position(|(_, bytes)| crate::comms::is_abort_flight_state(bytes))?;
        self.ordered.remove(index)
    }
    /// The Abort's FLIGHT_STATE=15 that joins its ABORT's write, if queued.
    pub(super) fn take_abort_flight_state(&mut self) -> Option<(u8, Vec<u8>)> {
        let packet = self.pop_abort_flight_state()?;
        self.control_bytes = self.control_bytes.saturating_add(packet.1.len());
        Some(packet)
    }
    /// The frame `backlog_pop` would take next from the priority lanes.
    pub(super) fn next_priority_frame(&self) -> Option<&Vec<u8>> {
        self.priorities
            .last_key_value()
            .and_then(|(_, queue)| queue.front())
    }
    /// Take the first priority-lane frame (highest priority, FIFO within it)
    /// that `matches`.
    pub(super) fn pop_first_matching(
        &mut self,
        matches: impl Fn(&[u8]) -> bool,
    ) -> Option<(u8, Vec<u8>)> {
        let (priority, index) = self.priorities.iter().rev().find_map(|(priority, queue)| {
            queue
                .iter()
                .position(|bytes| matches(bytes))
                .map(|index| (*priority, index))
        })?;
        let queue = self
            .priorities
            .get_mut(&priority)
            .expect("priority just found");
        let bytes = queue.remove(index).expect("index just found");
        if queue.is_empty() {
            self.priorities.remove(&priority);
        }
        if priority >= 254 {
            self.priority_bytes = self.priority_bytes.saturating_add(bytes.len());
        }
        Some((priority, bytes))
    }
    pub(super) fn pop(&mut self) -> Option<(u8, Vec<u8>)> {
        // An ABORT, then its FLIGHT_STATE=15, before anything else (pop_critical).
        if let Some(abort) = self.pop_first_matching(is_abort_frame) {
            return Some(abort);
        }
        if let Some(state) = self.pop_abort_flight_state() {
            return Some(state);
        }
        // The station heartbeat first (FC GND_TIMEOUT 3 s, about 70 B/s),
        // then receipts, then time sync, all ahead of bulk SDT.
        // A heartbeat goes ahead of waiting receipts at most once a second,
        // which bounds the FC's heartbeat gap without starving receipts.
        let overtake = self.receipts.is_empty()
            || self
                .heartbeat_overtook
                .is_none_or(|at| at.after(Duration::from_millis(1_000)).ready());
        if self.preserve_order
            && let Some(index) = overtake
                .then(|| {
                    liveness_compact_index(
                        self.ordered.iter().map(|(p, b)| (*p, &b[..])),
                        LIVENESS_PRIORITY,
                    )
                })
                .flatten()
                .inspect(|_| {
                    if !self.receipts.is_empty() {
                        self.heartbeat_overtook = Some(TxDeadline::now());
                    }
                })
                .or_else(|| {
                    self.receipts
                        .is_empty()
                        .then(|| {
                            liveness_compact_index(
                                self.ordered.iter().map(|(p, b)| (*p, &b[..])),
                                TIME_SYNC_PRIORITY,
                            )
                        })
                        .flatten()
                })
        {
            // The station heartbeat goes first (FC GND_TIMEOUT 3 s); it
            // depends only on its own earlier install, kept in order here.
            return self.ordered.remove(index);
        }
        if self.preserve_order {
            // Bound control bursts so schema/bootstrap still makes progress.
            if (!self.priorities.is_empty() || !self.receipts.is_empty())
                && (self.control_bytes < self.control_burst
                    || (self.ordered.is_empty() && self.routing.is_empty()))
            {
                // Separate receipt and application FIFOs: a new managed value
                // shares priority 255 with ACKs and otherwise sits behind the
                // whole ACK backlog. Bound application bursts too, so neither
                // side can starve the other. Stateful SDT order stays intact.
                // ABORT and operator commands first; then receipts and time
                // sync; the station's own retransmittable requests last.
                if self
                    .next_priority_frame()
                    .is_some_and(|bytes| own_retransmit(bytes))
                {
                    let packet = self
                        .pop_first_matching(urgent_control)
                        .or_else(|| self.receipts.pop_front())
                        .or_else(|| self.pop_first_matching(|bytes| !own_retransmit(bytes)));
                    if let Some(packet) = packet {
                        self.application_bytes = 0;
                        self.control_bytes = self.control_bytes.saturating_add(packet.1.len());
                        return Some(packet);
                    }
                }
                let packet = if !self.priorities.is_empty()
                    && (self.receipts.is_empty() || self.application_bytes < 256)
                {
                    let packet = backlog_pop(&mut self.priorities, &mut self.priority_bytes);
                    self.application_bytes = self
                        .application_bytes
                        .saturating_add(packet.as_ref().map_or(0, |(_, bytes)| bytes.len()));
                    packet
                } else {
                    self.application_bytes = 0;
                    self.receipts.pop_front()
                };
                self.control_bytes = self
                    .control_bytes
                    .saturating_add(packet.as_ref().map_or(0, |(_, payload)| payload.len()));
                return packet;
            }
            self.control_bytes = 0;
            // Alternate route repair and the stateful schema stream. Neither
            // may starve even under a sustained independent-control workload.
            if !self.routing.is_empty() && (self.ordered.is_empty() || !self.ordered_metadata_next)
            {
                self.ordered_metadata_next = true;
                self.routing.pop_front()
            } else {
                self.ordered_metadata_next = false;
                self.ordered.pop_front()
            }
        } else {
            backlog_pop(&mut self.priorities, &mut self.control_bytes)
        }
    }
}
