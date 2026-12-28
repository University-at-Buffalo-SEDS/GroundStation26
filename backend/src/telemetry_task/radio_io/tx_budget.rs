//! TX deadlines, parked frames and the `TxQueueBudget` ledger.

use super::*;

// A linked simulator runs MCU UARTs and modem budgets in virtual time. Using
// host wall time for this one pacer floods the simulated radio when emulation
// slows down, creating artificial receive backlogs and ACK latency. Normal
// GroundStation operation continues to use Instant, including ordinary HITL.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TxDeadline {
    pub(super) wall: std::time::Instant,
    pub(super) simulated_ms: Option<u64>,
}
#[cfg(test)]
thread_local! {
    /// A model clock for TxDeadline on this test thread.
    pub(super) static TEST_STATION_CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
pub(in crate::telemetry_task) fn set_test_station_clock(now_ms: Option<u64>) {
    TEST_STATION_CLOCK.with(|clock| clock.set(now_ms));
}
impl TxDeadline {
    pub(super) fn now() -> Self {
        #[cfg(test)]
        if let Some(now) = TEST_STATION_CLOCK.with(std::cell::Cell::get) {
            return Self {
                wall: std::time::Instant::now(),
                simulated_ms: Some(now),
            };
        }
        Self {
            wall: std::time::Instant::now(),
            simulated_ms: crate::simulation_clock_ms(),
        }
    }
    pub(super) fn after(self, delay: Duration) -> Self {
        Self {
            wall: self.wall + delay,
            simulated_ms: self
                .simulated_ms
                .map(|now| now.saturating_add(delay.as_millis() as u64)),
        }
    }
    pub(super) fn ready_at(self, wall: std::time::Instant, simulated_ms: Option<u64>) -> bool {
        match (self.simulated_ms, simulated_ms) {
            (Some(deadline), Some(now)) => now >= deadline,
            _ => wall >= self.wall,
        }
    }
    pub(super) fn ready(self) -> bool {
        let now = Self::now();
        self.ready_at(now.wall, now.simulated_ms)
    }
    /// Milliseconds since this instant, on the same clock as `ready`.
    pub(super) fn elapsed_ms(self) -> u64 {
        let now = Self::now();
        match (self.simulated_ms, now.simulated_ms) {
            (Some(then), Some(now)) => now.saturating_sub(then),
            _ => now.wall.saturating_duration_since(self.wall).as_millis() as u64,
        }
    }
}
/// Bounds accepted bytes until the generic worker finishes the physical write.
/// The router retains ownership of frames rejected with backpressure.
pub struct TxQueueBudget {
    pub(super) pending: AtomicUsize,
    pub(super) pending_control: AtomicUsize,
    pub(super) pending_ordinary: AtomicUsize,
    pub(super) limit: usize,
    pub(super) ordinary_limit: usize,
    pub(super) short_lookahead: bool,
    // Exact canonical command bytes, bounded by the same accepted-byte budget.
    // Keep this owner through queue pop and active/failed writes. Stateful SDT
    // and sequenced traffic must never be suppressed by a payload comparison.
    pub(super) pending_commands: Mutex<Vec<(u8, Vec<u8>)>>,
    // Keys identify the accepted Vec allocation, never equal application bytes.
    pub(super) write_leases: Mutex<Vec<(usize, usize, sedsnet::router::PackedWriteLease)>>,
    pub(super) recovery_classifier: RecoveryFrameClassifier,
    pub(super) refusals: TxRefusalCounters,
    /// Room held for a refused ordinary frame that must not starve (discovery
    /// announcements/topology/address/schema, or any frame over half the
    /// ordinary allowance). While fresh, every smaller ordinary frame must
    /// leave room for it, so a stream of short frames cannot hold it off.
    /// Live: DISCOVERY_SCHEMA had 0 sends against 1.37M refusals and
    /// DISCOVERY_ANNOUNCE about 1 per 30 s, the route TTL, so RF lost its
    /// route to the station and sent no telemetry.
    pub(super) large_waiter: Mutex<Option<Waiter>>,
    /// Last 16 admitted radio frames, one bit each: set for a
    /// MANAGED_VARIABLE_REQUEST. Time-free, so model-time tests behave.
    pub(super) recent_admissions: std::sync::atomic::AtomicU32,
    /// Radio only: ordinary frames accepted while the writer allowance was
    /// full, released to the writer in arrival order as completions free
    /// room. A refused frame is offered again by the router on every queue
    /// pass (each virtual millisecond), so a frame that only waits for the
    /// writer is parked here once instead of being refused hundreds of times.
    pub(super) parked: Mutex<VecDeque<Parked>>,
    pub(super) parked_total: std::sync::atomic::AtomicU64,
    pub(super) shed_frames: std::sync::atomic::AtomicU64,
    /// Forwarded managed-variable requests the station answers itself, kept off the radio.
    pub(super) station_answered_requests: std::sync::atomic::AtomicU64,
    /// Settings frames the primary sent on its owed turn (receipts never let it idle).
    pub(super) owed_settings_turns: std::sync::atomic::AtomicU64,
    /// Chunk transfers seen starting (id -> wraps a template install).
    pub(super) chunk_transfers: Mutex<VecDeque<(u32, bool)>>,
    /// Park drain alternates between chunks and other frames.
    pub(super) park_chunk_turn: std::sync::atomic::AtomicBool,
    /// Park capacity in frames (zero: never park).
    pub(super) park_frames: usize,
    /// Accepted offers (including parked) and finished writes, for the
    /// router worker's backoff while the radio only refuses.
    pub(super) admissions: std::sync::atomic::AtomicU64,
    pub(super) completions: std::sync::atomic::AtomicU64,
    /// Radio only: receipts accepted but not yet written, by allocation and
    /// meaning (type, acknowledged id, endpoints). A sender that sees no ACK
    /// retransmits every 200-250 ms and each copy that arrives is
    /// acknowledged again; on a backed-up uplink those identical receipts
    /// queued behind each other, delaying the next new receipt further.
    /// While one is still waiting to be written, a copy is redundant.
    pub(super) pending_receipts: Mutex<Vec<(usize, usize, u64)>>,
    pub(super) coalesced_receipts: std::sync::atomic::AtomicU64,
    /// Radio only: retries accepted and dropped because identical bytes were
    /// still waiting (a pending command or a parked canonical frame).
    pub(super) coalesced_frames: std::sync::atomic::AtomicU64,
    /// Radio: the writer's paced rate (bytes/s), 0 until known. Bounds what
    /// may wait by airtime instead of frame count.
    pub(super) paced_bytes_per_s: std::sync::atomic::AtomicU64,
    /// Radio: accepted time sync frames (allocation identity) and when they
    /// go stale; the writer drops them past that instead of sending late.
    pub(super) time_sync_expiry: Mutex<Vec<(usize, usize, TxDeadline)>>,
}
/// A frame the radio budget owns but has not yet handed to the writer. It
/// already holds its transport activity owner and write lease record.
pub(super) struct Parked {
    pub(super) priority: u8,
    pub(super) bytes: Vec<u8>,
    pub(super) protected: bool,
    /// Best-effort telemetry whose loss changes no peer state: its stream
    /// (wire type, or the compact template it refers to). Shed only behind a
    /// fresher parked frame of the same stream.
    pub(super) shed_stream: Option<u64>,
    /// An SDT chunk; `chunk_dictionary` when its transfer wraps a template
    /// install, which later compact frames depend on.
    pub(super) chunk: bool,
    pub(super) chunk_dictionary: bool,
    /// Replaceable frames (heartbeat, time sync, best-effort telemetry) are
    /// worthless once this old; they are dropped instead of sent late.
    pub(super) expires: Option<TxDeadline>,
    /// A replaceable template install: replaced only by a newer install.
    pub(super) install: bool,
    pub(super) lease: Option<sedsnet::router::PackedWriteLease>,
    pub(super) activity: Option<Arc<TransportTxActivity>>,
    pub(super) sender: mpsc::UnboundedSender<(u8, Vec<u8>)>,
}
/// The park takes every ordinary frame the writer cannot take yet, so the
/// router's shared TX queue never holds a radio backlog (on the bench it
/// reached 14k frames; the router serves that queue in priority order inside
/// a 3 ms pass, so umbilical commands and receipts waited behind refused
/// radio frames and every pass re-offered each of them). Bounded in frames
/// and bytes, and by airtime once the writer's paced rate is known. Only the
/// newest frame of a replaceable stream waits, and none waits past its
/// staleness age (dropped frames are counted in `shed_frames`).
pub(super) const PARKED_FRAMES: usize = 1024;
pub(super) const PARK_MAX_BYTES: usize = 64 * 1024;
/// Once the writer's paced rate is known, the park holds at most this much
/// airtime (bench Pi, S5=10: 1024 frames, 52 KB, about 50 s of air).
pub(super) const PARK_MAX_AIR_MS: u64 = 1_500;
pub(super) const PARK_MIN_BYTES: usize = 384;
/// Control frames (receipts, commands, canonical time sync) admitted ahead of
/// the writer: at most this much airtime once the paced rate is known.
pub(super) const CONTROL_MAX_AIR_MS: u64 = 1_000;
pub(super) const CONTROL_MIN_BYTES: usize = 256;
/// Age past which a replaceable frame is dropped instead of sent.
pub(super) const STALE_TELEMETRY_MS: u64 = 1_500;
pub(super) const STALE_TIME_SYNC_MS: u64 = 500;
/// The reservation belongs to the starving class, not to exact bytes: the
/// router re-encodes a refused frame on every offer (a fresh discovery
/// address or topology snapshot, an SDT template install that becomes a
/// compact reference), so a payload-hash owner never matched its own retry.
/// It then refused every other ordinary frame until it expired, was replaced
/// by the next re-encoded frame, and so on: about 2.3M of 2.6M radio refusals
/// in 120 virtual s were this reservation (full-network RFD simulation).
/// The held room may now be taken by a starving frame of the waiting type
/// (its own re-encoded retry), any must-not-starve discovery frame, or any
/// starving frame when the waiter's type is unknown (an SDT reference).
#[derive(Clone, Copy)]
pub(super) struct Waiter {
    /// The largest starving frame refused while this reservation is held.
    pub(super) len: usize,
    /// Wire type of the first starving frame refused, when known.
    pub(super) ty: Option<sedsnet::config::DataType>,
    /// Expires LARGE_WAITER_MS (station clock; virtual in the simulator)
    /// after the last starving refusal, so a frame the router retired or
    /// superseded cannot hold the room.
    pub(super) until: TxDeadline,
    /// Smaller frames refused for it since the last starving offer.
    pub(super) misses: u32,
}
/// How long a refused starving frame holds its reservation.
pub(super) const LARGE_WAITER_MS: u64 = 1_000;
pub(super) const WAITER_MAX_MISSES: u32 = 256;
/// MANAGED_VARIABLE_REQUEST may take at most this many of the last 16
/// admitted radio frames while other traffic is waiting; an idle link always
/// takes one. Requests toward an owner that never answers were about 78% of
/// the station's radio airtime (10/s) while the RF route kept reappearing.
pub(super) const MANAGED_REQUEST_SHARE_OF_16: u32 = 4;
/// Why the radio side callback refused a frame. Every refusal is a
/// backpressure retry the SDK repeats on its next queue pass: the frame is
/// never written, so refusals cost CPU, not airtime.
#[derive(Default)]
pub struct TxRefusalCounters {
    pub(super) duplicate_command: std::sync::atomic::AtomicU64,
    pub(super) control_budget: std::sync::atomic::AtomicU64,
    pub(super) ordinary_budget: std::sync::atomic::AtomicU64,
    pub(super) aggregate_ceiling: std::sync::atomic::AtomicU64,
    pub(super) large_frame_reservation: std::sync::atomic::AtomicU64,
    pub(super) managed_request_rate: std::sync::atomic::AtomicU64,
    pub(super) transport_busy: std::sync::atomic::AtomicU64,
    pub(super) other: std::sync::atomic::AtomicU64,
}
impl TxRefusalCounters {
    pub(super) fn bump(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}
pub(super) static RADIO_TX_BUDGET: OnceLock<Arc<TxQueueBudget>> = OnceLock::new();
/// Publish the radio side budget for `/api/network_diagnostics`.
pub fn register_radio_tx_budget(budget: Arc<TxQueueBudget>) {
    let _ = RADIO_TX_BUDGET.set(budget);
}
/// The radio writer's paced rate, so what the budget lets wait is bounded by
/// airtime (see `TxQueueBudget::set_paced_bytes_per_s`).
pub fn set_radio_paced_bytes_per_s(rate: u64) {
    if let Some(budget) = RADIO_TX_BUDGET.get() {
        budget.set_paced_bytes_per_s(rate);
    }
}
/// Radio side refusal reasons and the bytes currently owned by the writer.
pub fn radio_tx_budget_diagnostics() -> Option<serde_json::Value> {
    let budget = RADIO_TX_BUDGET.get()?;
    Some(budget.diagnostics())
}

impl TxQueueBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            pending: AtomicUsize::new(0),
            pending_control: AtomicUsize::new(0),
            pending_ordinary: AtomicUsize::new(0),
            limit,
            ordinary_limit: limit,
            short_lookahead: false,
            pending_commands: Mutex::new(Vec::new()),
            write_leases: Mutex::new(Vec::new()),
            recovery_classifier: Default::default(),
            refusals: TxRefusalCounters::default(),
            large_waiter: Mutex::new(None),
            recent_admissions: std::sync::atomic::AtomicU32::new(0),
            parked: Mutex::new(VecDeque::new()),
            parked_total: std::sync::atomic::AtomicU64::new(0),
            shed_frames: std::sync::atomic::AtomicU64::new(0),
            station_answered_requests: std::sync::atomic::AtomicU64::new(0),
            owed_settings_turns: std::sync::atomic::AtomicU64::new(0),
            chunk_transfers: Mutex::new(VecDeque::new()),
            park_chunk_turn: std::sync::atomic::AtomicBool::new(false),
            park_frames: 0,
            admissions: std::sync::atomic::AtomicU64::new(0),
            completions: std::sync::atomic::AtomicU64::new(0),
            pending_receipts: Mutex::new(Vec::new()),
            coalesced_receipts: std::sync::atomic::AtomicU64::new(0),
            coalesced_frames: std::sync::atomic::AtomicU64::new(0),
            paced_bytes_per_s: std::sync::atomic::AtomicU64::new(0),
            time_sync_expiry: Mutex::new(Vec::new()),
        }
    }
    /// The radio budget without its park: every frame that does not fit is
    /// refused, as before parking existed (reservation-only tests).
    #[cfg(test)]
    pub(super) fn new_radio_unparked(control_limit: usize, ordinary_limit: usize) -> Self {
        Self {
            park_frames: 0,
            ..Self::new_radio(control_limit, ordinary_limit)
        }
    }
    pub fn new_radio(control_limit: usize, ordinary_limit: usize) -> Self {
        Self {
            ordinary_limit: ordinary_limit.max(1).min(control_limit),
            short_lookahead: true,
            park_frames: PARKED_FRAMES,
            ..Self::new(control_limit)
        }
    }
    pub fn try_send(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        payload: &[u8],
    ) -> sedsnet::TelemetryResult<()> {
        self.try_send_inner(sender, priority, payload, None, None)
    }
    #[cfg(test)]
    pub fn try_send_leased(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        lease: sedsnet::router::PackedWriteLease,
    ) -> sedsnet::TelemetryResult<()> {
        self.try_send_inner(sender, priority, lease.bytes(), Some(&lease), None)
    }
    pub fn try_send_leased_tracked(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        lease: sedsnet::router::PackedWriteLease,
        activity: &Arc<TransportTxActivity>,
    ) -> sedsnet::TelemetryResult<()> {
        self.try_send_inner(
            sender,
            priority,
            lease.bytes(),
            Some(&lease),
            Some(activity),
        )
    }
    /// The radio writer's current paced rate, in bytes per second.
    pub fn set_paced_bytes_per_s(&self, rate: u64) {
        self.paced_bytes_per_s.store(rate, Ordering::Relaxed);
    }
    pub(super) fn air_bytes(&self, ms: u64, min: usize, max: usize) -> usize {
        match self.paced_bytes_per_s.load(Ordering::Relaxed) {
            0 => max,
            rate => usize::try_from(rate.saturating_mul(ms) / 1000)
                .unwrap_or(max)
                .clamp(min, max),
        }
    }
    /// Control bytes the writer sends before giving queued ordinary frames a
    /// turn: about half a second of airtime once the paced rate is known.
    pub(super) fn control_burst_bytes(&self) -> usize {
        if !self.short_lookahead {
            return MAX_CONTROL_BYTES;
        }
        self.air_bytes(500, 128, MAX_CONTROL_BYTES)
    }
    pub(super) fn park_cap_bytes(&self) -> usize {
        self.air_bytes(PARK_MAX_AIR_MS, PARK_MIN_BYTES, PARK_MAX_BYTES)
    }
    pub(super) fn control_cap_bytes(&self) -> usize {
        self.air_bytes(CONTROL_MAX_AIR_MS, CONTROL_MIN_BYTES, self.limit)
    }
    /// A frame that only the newest of its stream matters for, and how long
    /// it stays worth sending: best-effort telemetry and heartbeats
    /// (`shed_stream`) and time sync, which is useless once it has waited.
    pub(super) fn replaceable(&self, payload: &[u8]) -> Option<(u64, u64)> {
        use sedsnet::config::DataType;
        if let Some(stream) = self.shed_stream(payload) {
            return Some((stream, STALE_TELEMETRY_MS));
        }
        let time_sync = |ty: DataType| {
            matches!(
                ty,
                DataType::TimeSyncAnnounce | DataType::TimeSyncRequest | DataType::TimeSyncResponse
            )
        };
        if sedsnet::side_peek::is_side_transport_frame(payload) {
            if !sedsnet::side_peek::is_side_compact_frame(payload) {
                return None;
            }
            let template = sedsnet::side_peek::side_template_id(payload)?;
            return self
                .recovery_classifier
                .peek_type(payload)
                .is_some_and(time_sync)
                .then_some(((2u64 << 40) | u64::from(template), STALE_TIME_SYNC_MS));
        }
        let info = serialize::peek_frame_info(payload).ok()?;
        let ty = info.envelope.ty;
        time_sync(ty).then(|| {
            let mut key = (3u64 << 40) | u64::from(ty.as_u32());
            for target in info.envelope.target_senders.iter() {
                key = key.rotate_left(13) ^ *target;
            }
            (key, STALE_TIME_SYNC_MS)
        })
    }
    /// An SDT template install whose frame is best-effort telemetry, a
    /// heartbeat or time sync: its template stream. A newer install of the
    /// same template carries the same template and newer data, so it may
    /// replace an older parked one; an install is never dropped otherwise,
    /// since later compact frames depend on it.
    pub(super) fn replaceable_install(&self, payload: &[u8]) -> Option<u64> {
        use sedsnet::config::DataType;
        let (template, frame) = sedsnet::side_peek::side_full_frame(payload)?;
        let info = serialize::peek_frame_info(&frame).ok()?;
        let ty = info.envelope.ty;
        let best_effort = info.reliable.is_none()
            && info.envelope.target_senders.is_empty()
            && !sedsnet::is_reliable_type(ty)
            && !sedsnet::discovery::is_discovery_type(ty)
            && !is_operator_control_type(ty)
            && !matches!(
                ty,
                DataType::ManagedVariableRequest | DataType::ManagedVariableValue
            )
            && (!is_protected_type(Some(ty))
                || matches!(ty, DataType::TimeSyncAnnounce | DataType::TimeSyncRequest));
        best_effort.then_some((1u64 << 40) | u64::from(template))
    }
    /// Radio: a replaceable frame with no room is accepted and dropped. The
    /// router would otherwise keep it and offer it on every pass (130k
    /// HEARTBEAT re-offers in 20 s on the bench Pi), then send it stale; the
    /// next heartbeat or time sync supersedes it anyway.
    pub(super) fn drop_replaceable_or_refuse(
        &self,
        payload: &[u8],
    ) -> sedsnet::TelemetryResult<()> {
        if self.short_lookahead && self.replaceable(payload).is_some() {
            self.shed_frames.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        Err(sedsnet::TelemetryError::Io("side tx busy"))
    }
    pub(super) fn is_time_sync(&self, payload: &[u8]) -> bool {
        self.short_lookahead
            && self
                .replaceable(payload)
                .is_some_and(|(_, age)| age == STALE_TIME_SYNC_MS)
    }
    /// Remember when an accepted time sync frame goes stale.
    pub(super) fn note_time_sync(&self, bytes: &[u8], expires: TxDeadline) {
        let mut list = self.time_sync_expiry.lock().unwrap();
        if list.len() >= 64 {
            list.remove(0);
        }
        list.push((bytes.as_ptr() as usize, bytes.len(), expires));
    }
    /// True for an accepted time sync frame that waited past its age.
    pub(super) fn stale_time_sync(&self, payload: &[u8]) -> bool {
        let identity = (payload.as_ptr() as usize, payload.len());
        self.time_sync_expiry
            .lock()
            .unwrap()
            .iter()
            .any(|(ptr, len, expires)| (*ptr, *len) == identity && expires.ready())
    }
    pub(super) fn forget_time_sync(&self, payload: &[u8]) {
        let identity = (payload.as_ptr() as usize, payload.len());
        self.time_sync_expiry
            .lock()
            .unwrap()
            .retain(|(ptr, len, _)| (*ptr, *len) != identity);
    }
    /// Drop expired replaceable frames from the park.
    pub(super) fn drop_stale(&self, parked: &mut VecDeque<Parked>) {
        let now = TxDeadline::now();
        let mut index = 0;
        while index < parked.len() {
            if parked[index]
                .expires
                .is_some_and(|at| at.ready_at(now.wall, now.simulated_ms))
            {
                let frame = parked.remove(index).expect("index in range");
                self.retire_parked(frame);
            } else {
                index += 1;
            }
        }
    }
    pub(super) fn retire_parked(&self, frame: Parked) {
        self.forget_write_lease(&frame.bytes);
        self.forget_time_sync(&frame.bytes);
        if let Some(activity) = &frame.activity {
            activity.complete_frame(&frame.bytes);
        }
        self.shed_frames.fetch_add(1, Ordering::Relaxed);
    }
    pub fn diagnostics(&self) -> serde_json::Value {
        let r = &self.refusals;
        let load = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
        serde_json::json!({
            "pending_bytes": self.pending.load(Ordering::Acquire),
            "pending_control_bytes": self.pending_control.load(Ordering::Acquire),
            "pending_ordinary_bytes": self.pending_ordinary.load(Ordering::Acquire),
            "parked_frames": self.parked.lock().unwrap().len(),
            "parked_bytes": self.parked.lock().unwrap().iter().map(|p| p.bytes.len()).sum::<usize>(),
            "parked_total": self.parked_total.load(Ordering::Relaxed),
            "shed_frames": self.shed_frames.load(Ordering::Relaxed),
            "station_answered_requests": self.station_answered_requests.load(Ordering::Relaxed),
            "owed_settings_turns": self.owed_settings_turns.load(Ordering::Relaxed),
            "coalesced_receipts": self.coalesced_receipts.load(Ordering::Relaxed),
            "ordered_exhausted_by_type": ORDERED_EXHAUSTION.counts(),
            "unordered_exhausted_by_type": unordered_exhausted_counts(),
            "silent_owners_retired": silent_owner_counts(),
            "coalesced_frames": self.coalesced_frames.load(Ordering::Relaxed),
            "control_limit_bytes": self.limit,
            "ordinary_limit_bytes": self.ordinary_limit,
            "refusals": {
                "duplicate_command": load(&r.duplicate_command),
                "control_budget": load(&r.control_budget),
                "ordinary_budget": load(&r.ordinary_budget),
                "aggregate_ceiling": load(&r.aggregate_ceiling),
                "large_frame_reservation": load(&r.large_frame_reservation),
                "managed_request_rate": load(&r.managed_request_rate),
                "transport_busy": load(&r.transport_busy),
                "other": load(&r.other),
            },
            "meaning": "refusals are writer backpressure (frame kept by the router and retried); none of them reached the air. Parked frames were accepted while the writer allowance was full and go to the writer in order as it drains",
        })
    }
    /// Bytes a smaller (non-starving) frame must leave free for a fresh
    /// reservation. Zero for any starving frame: it may take the room.
    pub(super) fn large_reservation(
        &self,
        starving: bool,
        kind: Option<sedsnet::config::DataType>,
    ) -> usize {
        let mut slot = self.large_waiter.lock().unwrap();
        let Some(waiter) = slot.as_mut() else {
            return 0;
        };
        if waiter.misses >= WAITER_MAX_MISSES || waiter.until.ready() {
            *slot = None;
            return 0;
        }
        if starving && (waiter.ty.is_none() || waiter.ty == kind || must_not_starve_type(kind)) {
            waiter.misses = 0;
            return 0;
        }
        waiter.misses += 1;
        waiter.len
    }
    pub(super) fn note_large_waiter(&self, len: usize, ty: Option<sedsnet::config::DataType>) {
        let until = TxDeadline::now().after(Duration::from_millis(LARGE_WAITER_MS));
        let mut slot = self.large_waiter.lock().unwrap();
        let len = len.min(self.ordinary_limit);
        match slot.as_mut() {
            Some(waiter) => {
                waiter.len = waiter.len.max(len);
                waiter.until = until;
            }
            None => {
                *slot = Some(Waiter {
                    len,
                    ty,
                    until,
                    misses: 0,
                })
            }
        }
    }
    pub(super) fn clear_large_waiter(&self) {
        *self.large_waiter.lock().unwrap() = None;
    }
    /// A request is admissible on an idle radio, or while requests hold
    /// fewer than MANAGED_REQUEST_SHARE_OF_16 of the last 16 admissions.
    pub(super) fn managed_request_admissible(&self) -> bool {
        self.pending.load(Ordering::Acquire) == 0
            || self.recent_admissions.load(Ordering::Acquire).count_ones()
                < MANAGED_REQUEST_SHARE_OF_16
    }
    pub(super) fn try_send_inner(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        payload: &[u8],
        lease: Option<&sedsnet::router::PackedWriteLease>,
        activity: Option<&Arc<TransportTxActivity>>,
    ) -> sedsnet::TelemetryResult<()> {
        let mut stage = RefusalStage::Other;
        let result = self.try_send_admit(sender, priority, payload, lease, activity, &mut stage);
        if result.is_ok() {
            self.admissions.fetch_add(1, Ordering::Relaxed);
        }
        if result.is_ok() && self.short_lookahead {
            let request = u32::from(is_managed_variable_request(payload));
            let _ =
                self.recent_admissions
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                        Some(((bits << 1) | request) & 0xFFFF)
                    });
        }
        if result.is_err() {
            let r = &self.refusals;
            TxRefusalCounters::bump(match stage {
                RefusalStage::DuplicateCommand => &r.duplicate_command,
                RefusalStage::ControlBudget => &r.control_budget,
                RefusalStage::OrdinaryBudget => &r.ordinary_budget,
                RefusalStage::AggregateCeiling => &r.aggregate_ceiling,
                RefusalStage::LargeFrameReservation => &r.large_frame_reservation,
                RefusalStage::ManagedRequestRate => &r.managed_request_rate,
                RefusalStage::TransportBusy => &r.transport_busy,
                RefusalStage::Other => &r.other,
            });
        }
        result
    }
}
