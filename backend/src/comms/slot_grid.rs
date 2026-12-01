//! Numbered gap slots on RF's network-time turn grid (radio mesh plan Part A,
//! steps 2-4; reports/Custom RF frontend mesh design.md A2.1).
//!
//! RF opens a turn at every multiple of `GRID_PERIOD_MS` of SEDSnet network
//! time and starts UART writes only in the first `RF_WRITE_WINDOW_MS` of it,
//! leading each turn with a beacon (an RF "RB" command frame). The gap after
//! RF's air is numbered:
//!
//! | slot | owner | carries |
//! |---|---|---|
//! | 0 | station | the Abort (ABORT + its FLIGHT_STATE=15) first, then routine frames |
//! | 1 | RRLS | its HEALTH and mesh control, and its repeat of the station's Abort |
//! | 2 | station | small routine writes |
//!
//! A node writes only when one of its slots opens, on the grid it derives
//! from network time, whether or not it heard this turn's burst, so a missed
//! burst never puts a write at a random phase. The plan holds only while the
//! grid is locked (`GridLock`): network time is available, RF's beacons say
//! its turns follow the grid, and no AV-bay air is heard where the plan says
//! RF is quiet. Otherwise every caller keeps the heard-gap rules of before.
//!
//! All offsets are ms after the turn boundary on the writer's network clock.
//! `slot_plan_guards_hold` checks the guard arithmetic below.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

/// RF's turn period (profile `transport.turn_period_ms`). The plan is laid
/// out for this period only; any other period keeps the heard-gap rules.
pub(crate) const GRID_PERIOD_MS: u64 = 200;
/// RF starts UART writes only this long after the boundary (RF
/// `RADIO_TURN_BURST_MS`, 30 % of the period: at most 691 B at 115200 baud).
pub(crate) const RF_WRITE_WINDOW_MS: u64 = 60;
/// Latest end of RF's air: 691 B at 64 kbit/s is 86 ms, plus per-packet
/// framing and setup; the radio mesh report's model puts RF's air at +15 to
/// +115 ms (Appendix 1). Checked on the bench (HITL checklist).
pub(crate) const RF_AIR_END_MS: u64 = 115;
// RF's writes end before its air can, and its air ends before the gap.
const _: () = assert!(RF_WRITE_WINDOW_MS < RF_AIR_END_MS && RF_AIR_END_MS < GRID_PERIOD_MS);
/// ASYNC closes an air packet this long after the last UART byte (S6 = 10,
/// profile `modem.serial_break_ms`).
pub(crate) const SERIAL_BREAK_MS: u64 = 10;
/// TX setup after the packet closes: 4 ms + 0..3 ms jitter (RFD900x2 ASYNC
/// 4.03 bench, 2026-11-10; FirmwareSimulator SedsRadioMedium bench
/// calibration).
pub(crate) const TX_SETUP_MIN_MS: u64 = 4;
pub(crate) const TX_SETUP_JITTER_MS: u64 = 3;
/// Network-time error budget of a follower against the station (the time
/// source): RF and the RRLS each. The report bounds it at a quarter of the
/// slot guard (A2.1).
pub(crate) const NETWORK_TIME_ERROR_MS: u64 = 4;
/// A slot write must start within this long of the slot opening, or it waits
/// for the next slot (host scheduling lateness; the radio worker polls every
/// 1-2 ms).
pub(crate) const WRITE_START_WINDOW_MS: u64 = 3;
/// Spare ms kept between neighbouring air spans.
pub(crate) const GUARD_MARGIN_MS: u64 = 1;
/// UART and air rates of the shipped profile, and the modem's per-packet air
/// framing.
pub(crate) const UART_BAUD: u64 = 115_200;
pub(crate) const AIR_BPS: u64 = 64_000;
pub(crate) const AIR_FRAMING_BYTES: u64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotOwner {
    Station,
    Rrls,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot {
    pub index: u8,
    pub owner: SlotOwner,
    /// The slot opens for writes this many ms after the boundary.
    pub open_ms: u64,
    /// The latest air end allowed to a write started in the slot (ms after the
    /// boundary, on the writer's clock).
    pub air_deadline_ms: u64,
    /// The bytes a write started at the slot's opening carries within it.
    pub max_bytes: u64,
}
/// The station's safety slot is sized for the Abort pair (ABORT and its
/// FLIGHT_STATE=15, each in its RR envelope and UART frame); the RRLS's for
/// HEALTH or its Abort repeat. See `slot_plan_guards_hold`.
pub(crate) const SLOT0_BYTES: u64 = 120;
pub(crate) const SLOT1_BYTES: u64 = 80;
/// Microseconds from a write's first UART byte to the latest end of its air:
/// the start window, the UART time, S6, setup with jitter and the air time.
pub(crate) const fn write_span_us(bytes: u64) -> u64 {
    WRITE_START_WINDOW_MS * 1000
        + bytes * 10_000_000 / UART_BAUD
        + (SERIAL_BREAK_MS + TX_SETUP_MIN_MS + TX_SETUP_JITTER_MS) * 1000
        + (bytes + AIR_FRAMING_BYTES) * 8_000_000 / AIR_BPS
}
const fn ceil_ms(us: u64) -> u64 {
    us.div_ceil(1000)
}
/// RF's next turn: its earliest air on the station's clock.
pub(crate) const RF_NEXT_AIR_MS: u64 =
    GRID_PERIOD_MS + SERIAL_BREAK_MS + TX_SETUP_MIN_MS - NETWORK_TIME_ERROR_MS;
/// Slot 0 opens so its earliest air follows RF's latest air (RF may run
/// NETWORK_TIME_ERROR_MS late; the station is the time source).
const SLOT0_OPEN_MS: u64 =
    RF_AIR_END_MS + NETWORK_TIME_ERROR_MS + GUARD_MARGIN_MS - SERIAL_BREAK_MS - TX_SETUP_MIN_MS;
const SLOT0_END_MS: u64 = ceil_ms(SLOT0_OPEN_MS * 1000 + write_span_us(SLOT0_BYTES));
/// Slot 1 (the RRLS, up to NETWORK_TIME_ERROR_MS early on the station's
/// clock) opens so its earliest air follows slot 0's latest.
const SLOT1_OPEN_MS: u64 =
    SLOT0_END_MS + GUARD_MARGIN_MS + NETWORK_TIME_ERROR_MS - SERIAL_BREAK_MS - TX_SETUP_MIN_MS;
/// Slot 1's latest air on the station's clock (the RRLS may run late).
const SLOT1_END_MS: u64 =
    ceil_ms(SLOT1_OPEN_MS * 1000 + write_span_us(SLOT1_BYTES)) + NETWORK_TIME_ERROR_MS;
const SLOT2_OPEN_MS: u64 = SLOT1_END_MS + GUARD_MARGIN_MS - SERIAL_BREAK_MS - TX_SETUP_MIN_MS;
const SLOT2_DEADLINE_MS: u64 = RF_NEXT_AIR_MS - GUARD_MARGIN_MS;
/// The largest write that fits between `open_ms` and `deadline_ms`.
pub(crate) const fn bytes_within(open_ms: u64, deadline_ms: u64) -> u64 {
    let mut n = 0;
    while n < 1024 && open_ms * 1000 + write_span_us(n + 1) <= deadline_ms * 1000 {
        n += 1;
    }
    n
}
pub(crate) const SLOTS: [Slot; 3] = [
    Slot {
        index: 0,
        owner: SlotOwner::Station,
        open_ms: SLOT0_OPEN_MS,
        air_deadline_ms: SLOT0_END_MS,
        max_bytes: SLOT0_BYTES,
    },
    Slot {
        index: 1,
        owner: SlotOwner::Rrls,
        open_ms: SLOT1_OPEN_MS,
        // On the RRLS's own clock: its span, without the error added above.
        air_deadline_ms: SLOT1_END_MS - NETWORK_TIME_ERROR_MS,
        max_bytes: SLOT1_BYTES,
    },
    Slot {
        index: 2,
        owner: SlotOwner::Station,
        open_ms: SLOT2_OPEN_MS,
        air_deadline_ms: SLOT2_DEADLINE_MS,
        max_bytes: bytes_within(SLOT2_OPEN_MS, SLOT2_DEADLINE_MS),
    },
];
/// The safety slot of each owner: where an Abort goes.
pub(crate) const fn safety_slot(owner: SlotOwner) -> u8 {
    match owner {
        SlotOwner::Station => 0,
        SlotOwner::Rrls => 1,
    }
}

// --- The grid clock -------------------------------------------------------

/// The capacity model's clock: simulation ms when a simulation clock runs,
/// otherwise wall ms since the first call.
pub(crate) fn local_ms(wall: Instant, virtual_ms: Option<u64>) -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    virtual_ms.unwrap_or_else(|| {
        let epoch = *EPOCH.get_or_init(|| wall);
        wall.saturating_duration_since(epoch).as_millis() as u64
    })
}
/// Network ms minus `local_ms`, refreshed from the station router.
static NET_OFFSET_MS: AtomicI64 = AtomicI64::new(0);
static NET_VALID: AtomicBool = AtomicBool::new(false);
static NET_SAMPLED_AT: AtomicU64 = AtomicU64::new(u64::MAX);
/// Network time this old is no longer used for the grid.
const NET_SAMPLE_MAX_AGE_MS: u64 = 2_000;
/// Refreshes the grid's network-time offset from the station router (called
/// from the router worker, outside the radio writer's locks). The station's
/// network time is slewed, never stepped in flight, so sampling every
/// 20 ms keeps the offset within a fraction of a ms.
pub(crate) fn note_network_time(router: &sedsnet::router::Router) {
    let local = local_ms(Instant::now(), crate::simulation_clock_ms());
    let last = NET_SAMPLED_AT.load(Ordering::Acquire);
    if last != u64::MAX && local.saturating_sub(last) < 20 {
        return;
    }
    match router.network_time_ms().filter(|ms| *ms != 0) {
        Some(net) => set_network_time(local, net),
        None => NET_VALID.store(false, Ordering::Release),
    }
}
pub(crate) fn set_network_time(local: u64, net: u64) {
    NET_OFFSET_MS.store(net as i64 - local as i64, Ordering::Release);
    NET_SAMPLED_AT.store(local, Ordering::Release);
    NET_VALID.store(true, Ordering::Release);
}
/// Network ms at local ms `local`, if network time is current.
pub(crate) fn network_ms(local: u64) -> Option<u64> {
    if !NET_VALID.load(Ordering::Acquire) {
        return None;
    }
    let sampled = NET_SAMPLED_AT.load(Ordering::Acquire);
    if sampled == u64::MAX || local.saturating_sub(sampled) > NET_SAMPLE_MAX_AGE_MS {
        return None;
    }
    u64::try_from(local as i64 + NET_OFFSET_MS.load(Ordering::Acquire)).ok()
}
/// (turn index, ms into the turn) at network ms `net`.
pub(crate) fn turn_phase(net: u64) -> (u64, u64) {
    (net / GRID_PERIOD_MS, net % GRID_PERIOD_MS)
}

// --- RF's beacon and the lock ---------------------------------------------

/// RF's per-turn beacon: a UART command frame `52 42 01 seq flags state`.
pub(crate) const BEACON_MAGIC: [u8; 2] = [0x52, 0x42];
pub(crate) const BEACON_VERSION: u8 = 1;
/// Flags: bit 0 RF's turns follow the grid; bit 1 RF's flight state reads
/// Aborted (informational: the Abort is confirmed from the AV-bay boards'
/// own reports, see air_turn::abort_sticky_owed).
pub(crate) const BEACON_FLAG_LOCKED: u8 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Beacon {
    pub turn_seq: u8,
    pub flags: u8,
    /// RF's cached flight state, 0xFF when it holds none.
    pub flight_state: u8,
}
pub(crate) fn parse_beacon(payload: &[u8]) -> Option<Beacon> {
    (payload.len() >= 6 && payload[..2] == BEACON_MAGIC && payload[2] == BEACON_VERSION).then(
        || Beacon {
            turn_seq: payload[3],
            flags: payload[4],
            flight_state: payload[5],
        },
    )
}
/// A locked beacon keeps the grid in use this long without another: through
/// fades the ground nodes keep writing in their slots (the point of the grid).
/// An RF that restarts unlocked is caught by the air check below sooner.
pub(crate) const GRID_LOCK_HOLD_MS: u64 = 30_000;
/// AV-bay air heard this far into the turn means RF's air is off the plan.
/// RF's air ends by RF_AIR_END_MS (+ its clock error) and the host stamps a
/// frame within a few ms of its last byte, so heard air between this and the
/// next turn's earliest air is out of plan.
pub(crate) const OFF_GRID_AIR_FROM_MS: u64 = RF_AIR_END_MS + NETWORK_TIME_ERROR_MS + 6;
/// This many off-plan AV-bay frames within OFF_GRID_WINDOW_MS drop the lock
/// for OFF_GRID_HOLDOFF_MS (back to the heard-gap rules).
pub(crate) const OFF_GRID_VIOLATIONS: usize = 3;
pub(crate) const OFF_GRID_WINDOW_MS: u64 = 2_000;
pub(crate) const OFF_GRID_HOLDOFF_MS: u64 = 5_000;
#[derive(Default, Debug)]
pub(crate) struct GridLock {
    beacon_locked_at: Option<u64>,
    violations: Vec<u64>,
    holdoff_until: Option<u64>,
    pub(crate) last_beacon: Option<(u64, Beacon)>,
    pub(crate) off_grid_total: u64,
}
impl GridLock {
    pub(crate) fn note_beacon(&mut self, local: u64, beacon: Beacon) {
        self.last_beacon = Some((local, beacon));
        if beacon.flags & BEACON_FLAG_LOCKED != 0 {
            self.beacon_locked_at = Some(local);
        } else {
            // RF says its turns are traffic-triggered: the plan does not hold.
            self.beacon_locked_at = None;
        }
    }
    /// AV-bay air heard (its last byte) at ms `phase` of a turn.
    pub(crate) fn note_av_bay_air(&mut self, local: u64, phase: u64) {
        if phase < OFF_GRID_AIR_FROM_MS {
            return;
        }
        self.off_grid_total += 1;
        self.violations
            .retain(|at| local.saturating_sub(*at) < OFF_GRID_WINDOW_MS);
        self.violations.push(local);
        if self.violations.len() >= OFF_GRID_VIOLATIONS {
            self.violations.clear();
            self.holdoff_until = Some(local + OFF_GRID_HOLDOFF_MS);
            log::warn!(
                "radio slot grid: AV-bay air heard off the grid; heard-gap turns for {} ms",
                OFF_GRID_HOLDOFF_MS
            );
        }
    }
    pub(crate) fn locked(&self, local: u64) -> bool {
        self.holdoff_until.is_none_or(|until| local >= until)
            && self
                .beacon_locked_at
                .is_some_and(|at| local.saturating_sub(at) <= GRID_LOCK_HOLD_MS)
    }
}
pub(crate) static GRID_LOCK: std::sync::Mutex<GridLock> = std::sync::Mutex::new(GridLock {
    beacon_locked_at: None,
    violations: Vec::new(),
    holdoff_until: None,
    last_beacon: None,
    off_grid_total: 0,
});
/// The slot rules are opt-in: GS_RADIO_SLOTS=1 (GS and RRLS processes).
/// Off, a locked grid changes nothing on the ground: the heard-gap rules,
/// with the sticky Abort copies, apply. They stay off by default until the
/// full-bay simulation's station uplink passes with them (see
/// docs/backend/radio-slot-grid.md "Status").
pub(crate) fn slots_enabled() -> bool {
    #[cfg(test)]
    if TEST_GRID_OFFSET.with(|offset| offset.get()).is_some() {
        return true;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GS_RADIO_SLOTS").is_ok_and(|v| v == "1"))
}
/// The grid in use now: (turn index, ms into the turn), when slots are enabled
/// and the grid is locked.
pub(crate) fn grid_now(local: u64) -> Option<(u64, u64)> {
    if !slots_enabled() {
        return None;
    }
    #[cfg(test)]
    {
        // Unit tests lock a grid for their own thread only, so the
        // process-wide lock never leaks into parallel tests.
        TEST_GRID_OFFSET
            .with(|offset| offset.get())
            .map(|offset| turn_phase((local as i64 + offset) as u64))
    }
    #[cfg(not(test))]
    {
        grid_now_locked(local)
    }
}
#[cfg(test)]
thread_local! {
    /// network ms - local ms of this test thread's locked grid (None: unlocked).
    pub(crate) static TEST_GRID_OFFSET: std::cell::Cell<Option<i64>> =
        const { std::cell::Cell::new(None) };
}
/// Locks this test thread's grid so that local ms `local` is `phase` ms into a
/// turn (None unlocks it).
#[cfg(test)]
pub(crate) fn lock_grid_for_test(at: Option<(u64, u64)>) {
    TEST_GRID_OFFSET.with(|offset| {
        offset.set(at.map(|(local, phase)| (1_800_000_000_000i64 + phase as i64) - local as i64))
    });
}
#[cfg_attr(test, allow(dead_code))]
fn grid_now_locked(local: u64) -> Option<(u64, u64)> {
    let net = network_ms(local)?;
    GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .locked(local)
        .then(|| turn_phase(net))
}
/// Called for every heard frame command payload and every AV-bay frame.
pub(crate) fn note_heard(payload: &[u8], av_bay: bool, local: u64) {
    let beacon = parse_beacon(payload);
    if beacon.is_none() && !av_bay {
        return;
    }
    let mut lock = GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(beacon) = beacon {
        lock.note_beacon(local, beacon);
    }
    if av_bay && let Some(net) = network_ms(local) {
        lock.note_av_bay_air(local, turn_phase(net).1);
    }
}
/// The slot of `owner` open now at ms `phase` of the turn, if any.
pub(crate) fn open_slot(owner: SlotOwner, phase: u64) -> Option<Slot> {
    SLOTS.iter().copied().find(|slot| {
        slot.owner == owner && phase >= slot.open_ms && phase < slot.open_ms + WRITE_START_WINDOW_MS
    })
}
/// The bytes one write started in `slot` may carry (its start window's
/// lateness is already in `write_span_us`).
pub(crate) const fn slot_capacity(slot: Slot) -> u64 {
    bytes_within(slot.open_ms, slot.air_deadline_ms)
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = GridLock::default();
    NET_VALID.store(false, Ordering::Release);
    NET_SAMPLED_AT.store(u64::MAX, Ordering::Release);
}

#[cfg(test)]
#[path = "slot_grid_tests.rs"]
mod tests;
