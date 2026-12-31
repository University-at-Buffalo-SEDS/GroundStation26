//! Write windows on RF's network-time turn grid (radio mesh plan Part A,
//! steps 2-4; reports/Custom RF frontend mesh design.md A2.1).
//!
//! RF opens a turn at every multiple of `GRID_PERIOD_MS` of SEDSnet network
//! time and starts UART writes only in the first `RF_WRITE_WINDOW_MS` of it,
//! leading each turn with a beacon (an RF "RB" command frame). The gap after
//! RF's air belongs to the ground nodes:
//!
//! | ms after the boundary | owner | carries |
//! |---|---|---|
//! | 106 .. air end 173 | station | the Abort (ABORT + its FLIGHT_STATE=15) first, then routine frames |
//! | 173 .. 209 | station, only while no RRLS is heard | routine frames, in a modem packet of their own |
//! | 164 .. air end 205 | RRLS | its HEALTH and mesh control, and its repeat of the station's Abort |
//!
//! A node writes only inside its own window, on the grid it derives from
//! network time, whether or not it heard this turn's burst, so a missed burst
//! never puts a write at a random phase. Inside its window it writes as many
//! frames and modem packets as end on air by the window's deadline: every
//! write is placed against the latest air end of what the node already wrote
//! in the turn (`WindowCursor`), with the modem's serial break, TX setup and
//! air time at their bench worst cases. The plan holds only while the grid is
//! locked (`GridLock`): network time is available, RF's beacons say its turns
//! follow the grid, and no AV-bay air is heard where the plan says RF is
//! quiet. Otherwise every caller keeps the heard-gap rules of before.
//!
//! All offsets are ms after the turn boundary on the writer's network clock.
//! `window_guards_hold` checks the guard arithmetic below.
//!
//! The table is link version 1 (the default). Link version 2 (profile
//! `transport.link_version` = 2, radio link design revision 8, rows A2-A4)
//! runs a 250 ms turn: station 106 .. air end 200 (259 with no RRLS heard),
//! RRLS 191 .. air end 255, a 248 B Abort pair budget and a 200 B RRLS slot,
//! and admits every write by its actual size (`TurnPlan`).

use super::mac_policy;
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
/// The radio backend: the RFD900x in ASYNC mode (mac_policy::RFD900X_ASYNC).
pub(crate) const PHY: mac_policy::Phy = mac_policy::RFD900X_ASYNC;
/// ASYNC closes an air packet this long after the last UART byte (S6 = 10,
/// profile `modem.serial_break_ms`).
pub(crate) const SERIAL_BREAK_MS: u64 = PHY.packet_close_ms;
/// TX setup after the packet closes: 4 ms (+ 0..3 ms jitter, PHY).
pub(crate) const TX_SETUP_MIN_MS: u64 = PHY.tx_setup_min_ms;
/// Network-time error budget of a follower against the station (the time
/// source): RF and the RRLS each. RF sets its beacon's locked flag only while
/// its own error bound is within this (RFBoard26 radio_turn_grid.h).
pub(crate) const NETWORK_TIME_ERROR_MS: u64 = 4;
/// From the admission check to the write's first UART bit: the 1 ms grain of
/// the grid clock plus the host's write latency (the check and the write run
/// back to back under the writer's lock).
pub(crate) const WRITE_LATENCY_MS: u64 = 2;
/// Spare ms kept between neighbouring air spans.
pub(crate) const GUARD_MARGIN_MS: u64 = 1;
/// The RRLS's slot holds HEALTH or its Abort repeat (the ABORT alone, 79-81 B:
/// its varint fields vary by a few bytes).
pub(crate) const RRLS_SLOT_BYTES: u64 = 88;
/// Budget for the Abort pair (ABORT and its FLIGHT_STATE=15, each in its RR
/// envelope and UART frame: 112 B, see
/// `abort_pair_fits_the_station_window_and_the_abort_fits_the_rrls_slot`).
pub(crate) const ABORT_PAIR_BYTES: u64 = 120;
pub(crate) const GRID: mac_policy::Grid = mac_policy::Grid {
    period_ms: GRID_PERIOD_MS,
    rf_air_end_ms: RF_AIR_END_MS,
    time_error_ms: NETWORK_TIME_ERROR_MS,
    write_latency_ms: WRITE_LATENCY_MS,
    margin_ms: GUARD_MARGIN_MS,
    rrls_slot_bytes: RRLS_SLOT_BYTES,
    abort_pair_bytes: ABORT_PAIR_BYTES,
};
/// The turn plan (mac_policy::plan): RF, the station (the Abort first), the
/// RRLS last, so an RRLS that hears the station's Abort copy repeats it in
/// the same turn.
pub(crate) const PLAN: mac_policy::Plan = mac_policy::plan(PHY, GRID);

/// The radio link version (profile `transport.link_version`). The constants
/// above are version 1's; `turn_plan()` is the plan in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LinkVersion {
    /// Today's link: `A5 5A`/`A6 5B` framing, the RR envelope on station
    /// writes, beacon v1 and the 200 ms plan with budget admission.
    V1,
    /// Framing v2 (5 B header with CRC-8), station writes without the RR
    /// envelope, beacon v2 and the 250 ms plan with actual-size admission.
    V2,
}
/// One link version's turn plan and the constants that go with it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TurnPlan {
    pub version: LinkVersion,
    pub grid: mac_policy::Grid,
    pub plan: mac_policy::Plan,
    /// RF starts UART writes only this long after the boundary (absolute).
    pub rf_write_window_ms: u64,
    /// Every n-th turn the station keeps the RRLS's slot clear even alone.
    pub join_turn_every: u64,
    /// The beacon link metric's memory in turns (about 6.5 s either way).
    pub link_metric_ewma_turns: f64,
    /// Writes are admitted by their actual size: an Abort-critical write
    /// while its own bytes still end by the shared deadline (not only while
    /// the budget would), and a write no window can carry is refused and
    /// logged instead of running past its deadline (rows A2, A4).
    pub actual_size_admission: bool,
    /// The beacon version RF sends with this plan.
    pub beacon_version: u8,
    /// When the extra copies of an Abort's FLIGHT_STATE=15 are due after its
    /// write (`air_turn::AbortStateBurst`): the next turn's window and the
    /// one after, the same share of the turn in either version.
    pub abort_state_copy_offsets_ms: [u64; 2],
    /// Longest RR mesh control alone waits for the station's turn
    /// (`mesh_control_may_bypass`): a quarter turn past one period, so
    /// it bounds only a turn that never comes.
    pub mesh_control_turn_hold_ms: u64,
}
pub(crate) const PLAN_V1: TurnPlan = TurnPlan {
    version: LinkVersion::V1,
    grid: GRID,
    plan: PLAN,
    rf_write_window_ms: RF_WRITE_WINDOW_MS,
    join_turn_every: JOIN_TURN_EVERY,
    link_metric_ewma_turns: mac_policy::LINK_METRIC_EWMA_TURNS,
    actual_size_admission: false,
    beacon_version: BEACON_VERSION,
    abort_state_copy_offsets_ms: super::air_turn::ABORT_STATE_COPY_OFFSETS_MS,
    mesh_control_turn_hold_ms: super::air_turn::MESH_CONTROL_TURN_HOLD_MS,
};
/// Link version 2 (approved, radio link design 5.2): RF's burst pinned at an
/// absolute 60 ms of write with its air done by 115 ms, a 250 ms period, the
/// largest radio-side ABORT pair (247 B with its two 5 B headers) under a
/// 248 B budget and a 200 B RRLS slot (a 156 B ABORT repeat fits).
pub(crate) const GRID_V2: mac_policy::Grid = mac_policy::Grid {
    period_ms: 250,
    rrls_slot_bytes: 200,
    abort_pair_bytes: 248,
    ..GRID
};
pub(crate) const PLAN_V2: TurnPlan = TurnPlan {
    version: LinkVersion::V2,
    grid: GRID_V2,
    plan: mac_policy::plan(PHY, GRID_V2),
    rf_write_window_ms: 60,
    join_turn_every: 4,
    link_metric_ewma_turns: 26.0,
    actual_size_admission: true,
    beacon_version: 2,
    // 110 and 220 ms of a 200 ms turn, scaled to 250 ms.
    abort_state_copy_offsets_ms: [138, 275],
    // 250 ms of a 200 ms turn (1.25 turns), scaled to 250 ms: HEALTH stays
    // at most 500 + 313 ms apart, inside the 2 s leases.
    mesh_control_turn_hold_ms: 313,
};
// Version 2's plan (design 5.2): RF's next air 260, station 106 -> 200 (259
// alone), the owed pair's latest check 125, RRLS 191 -> 255.
const _: () = assert!(
    PLAN_V2.plan.rf_next_air_ms == 260
        && PLAN_V2.plan.station_open_ms == 106
        && PLAN_V2.plan.station_deadline_ms == 200
        && PLAN_V2.plan.station_alone_deadline_ms == 259
        && PLAN_V2.plan.abort_latest_open_ms == 125
        && PLAN_V2.plan.rrls_open_ms == 191
        && PLAN_V2.plan.rrls_deadline_ms == 255
        && PLAN_V2.rf_write_window_ms < PLAN_V2.grid.rf_air_end_ms
);
/// The largest Abort-critical write of one frame as the writer counts it on
/// link version 2: an ABORT of the radio side's largest frame
/// (`RADIO_SIDE_MAX_FRAME_BYTES`), its 1 B RR marker (counted, though v2
/// drops it) and the 5 B v2 header. An RRLS repeats exactly this.
pub(crate) const V2_ABORT_WRITE_MAX_BYTES: u64 = crate::RADIO_SIDE_MAX_FRAME_BYTES as u64
    + crate::rrls::RR_SELF_CHECKED_OVERHEAD as u64
    + super::link_frame_v2::HEADER_BYTES as u64;
/// Bound of the station's FLIGHT_STATE=15 SEDSnet frame that rides behind
/// the ABORT: with its e2e contract carrying 3 managed owners it is 69 B
/// (59 B with 2; gs-abort-size), plus margin.
pub(crate) const ABORT_STATE_FRAME_MAX_BYTES: u64 = 80;
/// The largest Abort pair as the writer counts it on link version 2: the
/// largest one-frame ABORT and the FLIGHT_STATE=15 bound, each with its
/// counted RR marker and 5 B header (284 B).
pub(crate) const V2_ABORT_PAIR_MAX_BYTES: u64 = V2_ABORT_WRITE_MAX_BYTES
    + ABORT_STATE_FRAME_MAX_BYTES
    + crate::rrls::RR_SELF_CHECKED_OVERHEAD as u64
    + super::link_frame_v2::HEADER_BYTES as u64;
/// The pair on the real topology with the umbilical up (gs-abort-size): the
/// ABORT's e2e contract freezes FC, VB, AB and DAQ (k = 4), 185-193 B, and
/// FLIGHT_STATE=15 carries 3 managed owners, 69 B: at most 274 B counted.
pub(crate) const V2_K4_ABORT_PAIR_BYTES: u64 = 274;
// An Abort-critical write is never refused for size (row A4; a manual ABORT
// always goes through): the largest ABORT fits the RRLS's slot, and the
// largest pair (the k = 4 pair too) the station's window up to the shared
// deadline. Anything larger is still sent, late (`safety_slot_open_for`).
const _: () = assert!(
    V2_ABORT_WRITE_MAX_BYTES <= PLAN_V2.largest_write(SlotOwner::Rrls, true, false)
        && V2_K4_ABORT_PAIR_BYTES <= V2_ABORT_PAIR_MAX_BYTES
        && V2_ABORT_PAIR_MAX_BYTES <= PLAN_V2.largest_write(SlotOwner::Station, true, false)
);
/// The link version in use: the active RFD profile's (version 1 without
/// one, `link_version_of`). A unit test may select another for its own
/// thread; otherwise tests see the profile like the station does.
pub(crate) fn link_version() -> LinkVersion {
    #[cfg(test)]
    if let Some(version) = TEST_LINK_VERSION.with(std::cell::Cell::get) {
        return version;
    }
    link_version_of(super::rfd_profile::active())
}
/// The link version a profile selects (`transport.link_version`); version 1
/// without a profile.
pub(crate) fn link_version_of(profile: Option<&super::rfd_profile::Profile>) -> LinkVersion {
    profile.map_or(LinkVersion::V1, |p| p.link_version())
}
#[cfg(test)]
thread_local! {
    static TEST_LINK_VERSION: std::cell::Cell<Option<LinkVersion>> =
        const { std::cell::Cell::new(None) };
}
/// Selects this test thread's link version.
#[cfg(test)]
pub(crate) fn set_link_version_for_test(version: LinkVersion) {
    TEST_LINK_VERSION.with(|v| v.set(Some(version)));
}
/// The turn plan of the link version in use.
pub(crate) fn turn_plan() -> &'static TurnPlan {
    match link_version() {
        LinkVersion::V1 => &PLAN_V1,
        LinkVersion::V2 => &PLAN_V2,
    }
}
impl TurnPlan {
    /// The window of `owner` in `turn` (see `window`).
    pub(crate) const fn window(&self, owner: SlotOwner, turn: u64, alone: bool) -> Window {
        match owner {
            SlotOwner::Station => Window {
                owner,
                open_ms: self.plan.station_open_ms,
                deadline_ms: if alone && turn % self.join_turn_every != 0 {
                    self.plan.station_alone_deadline_ms
                } else {
                    self.plan.station_deadline_ms
                },
            },
            SlotOwner::Rrls => Window {
                owner,
                open_ms: self.plan.rrls_open_ms,
                deadline_ms: self.plan.rrls_deadline_ms,
            },
        }
    }
    /// The deadline that keeps the other ground node's air clear.
    pub(crate) const fn shared_deadline_ms(&self, owner: SlotOwner) -> u64 {
        match owner {
            SlotOwner::Station => self.plan.station_deadline_ms,
            SlotOwner::Rrls => self.plan.rrls_deadline_ms,
        }
    }
    /// The budget an Abort-critical write of `owner` is planned for.
    pub(crate) const fn abort_bytes(&self, owner: SlotOwner) -> u64 {
        match owner {
            SlotOwner::Station => self.grid.abort_pair_bytes,
            SlotOwner::Rrls => self.grid.rrls_slot_bytes,
        }
    }
    /// (turn index, ms into the turn) at network ms `net`.
    pub(crate) const fn turn_phase(&self, net: u64) -> (u64, u64) {
        (net / self.grid.period_ms, net % self.grid.period_ms)
    }
    /// The most bytes a write of `owner` can ever carry: one write into an
    /// idle modem at the window's opening, ending by the shared deadline
    /// (an Abort-critical write) or by the window's latest deadline
    /// (`alone`: no RRLS heard, so the station may run on).
    pub(crate) const fn largest_write(&self, owner: SlotOwner, safety: bool, alone: bool) -> u64 {
        let open = self.window(owner, 1, false).open_ms;
        let deadline = if safety {
            self.shared_deadline_ms(owner)
        } else {
            self.window(owner, 1, alone).deadline_ms
        };
        bytes_within(open, deadline)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotOwner {
    Station,
    Rrls,
}

/// UART time of `bytes` (8N1), us.
pub(crate) const fn uart_us(bytes: u64) -> u64 {
    PHY.host_us(bytes)
}
/// Air time of `bytes` sent as one run of modem packets, us.
pub(crate) const fn air_us(bytes: u64) -> u64 {
    PHY.air_us(bytes)
}
/// Microseconds from the admission check of a write into an idle modem to the
/// latest end of its air.
pub(crate) const fn write_span_us(bytes: u64) -> u64 {
    PHY.write_span_us(bytes, WRITE_LATENCY_MS)
}
/// The largest write into an idle modem, checked at `open_ms`, whose air ends
/// by `deadline_ms`.
pub(crate) const fn bytes_within(open_ms: u64, deadline_ms: u64) -> u64 {
    let mut n = 0;
    while n < 1024 && open_ms * 1000 + write_span_us(n + 1) <= deadline_ms * 1000 {
        n += 1;
    }
    n
}
pub(crate) const RF_NEXT_AIR_MS: u64 = PLAN.rf_next_air_ms;
pub(crate) const STATION_OPEN_MS: u64 = PLAN.station_open_ms;
pub(crate) const RRLS_DEADLINE_MS: u64 = PLAN.rrls_deadline_ms;
pub(crate) const RRLS_OPEN_MS: u64 = PLAN.rrls_open_ms;
pub(crate) const STATION_DEADLINE_MS: u64 = PLAN.station_deadline_ms;
pub(crate) const STATION_ALONE_DEADLINE_MS: u64 = PLAN.station_alone_deadline_ms;
pub(crate) const ABORT_LATEST_OPEN_MS: u64 = PLAN.abort_latest_open_ms;
const _: () = assert!(
    STATION_OPEN_MS < ABORT_LATEST_OPEN_MS
        && STATION_DEADLINE_MS < RRLS_OPEN_MS + SERIAL_BREAK_MS + TX_SETUP_MIN_MS
        && RRLS_DEADLINE_MS + NETWORK_TIME_ERROR_MS < RF_NEXT_AIR_MS
        && STATION_ALONE_DEADLINE_MS < RF_NEXT_AIR_MS
);
/// Every JOIN_TURN_EVERY-th turn the station keeps to STATION_DEADLINE_MS even
/// with no RRLS heard, so an RRLS that joins is heard within a second.
pub(crate) const JOIN_TURN_EVERY: u64 = 5;
/// The station uses the RRLS's part of the turn only once it has heard no
/// RRLS frame for this long.
pub(crate) const RRLS_ABSENT_HOLD_MS: u64 = 10_000;

/// A node's write window in one turn: writes are checked from `open_ms` and
/// their air ends by `deadline_ms` (the writer's clock).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub owner: SlotOwner,
    pub open_ms: u64,
    pub deadline_ms: u64,
}
/// The window of `owner` in `turn` on the plan in use. `alone`: the station
/// has heard no RRLS for RRLS_ABSENT_HOLD_MS and owes no Abort (station
/// only).
pub(crate) fn window(owner: SlotOwner, turn: u64, alone: bool) -> Window {
    turn_plan().window(owner, turn, alone)
}
/// The bytes one write into an idle modem at the window's opening carries.
pub(crate) const fn window_capacity(window: Window) -> u64 {
    bytes_within(window.open_ms, window.deadline_ms)
}
/// The deadline that keeps the RRLS's slot clear (the station's own part of
/// the turn; the RRLS's whole slot), on the plan in use.
pub(crate) fn shared_deadline_ms(owner: SlotOwner) -> u64 {
    turn_plan().shared_deadline_ms(owner)
}
/// What an Abort-critical write of `owner` is budgeted for (station: the
/// Abort pair; RRLS: its ABORT repeat), on the plan in use.
pub(crate) fn abort_bytes(owner: SlotOwner) -> u64 {
    turn_plan().abort_bytes(owner)
}

/// Where a node's writes in its window of one turn end on air at the latest.
/// The modem joins bytes that reach it within S6 of each other into one air
/// packet; a later write is a packet of its own, sent after the earlier ones.
/// Each write is placed both ways and the later end is kept, so the bound
/// holds whatever the modem made of a write near the S6 boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowCursor {
    turn: Option<u64>,
    /// Latest air end of everything written this turn (us into the turn).
    end_us: u64,
    /// The packet still open: its bytes, its last UART bit at the earliest
    /// and at the latest, and the latest air end of the packets before it.
    packet_bytes: u64,
    uart_end_min_us: u64,
    uart_end_us: u64,
    before_us: u64,
    /// The open packet may end past the shared deadline: frames may join it.
    packet_extends: bool,
}
/// A write placed by `WindowCursor::place`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    /// Latest end of its air (us into the turn).
    pub end_us: u64,
    /// It may join the open packet (reaches the modem within S6 of it).
    pub joins: bool,
    /// The open packet ends past the shared deadline already.
    pub packet_extends: bool,
    /// It surely joins the open packet.
    pub must_join: bool,
}
impl WindowCursor {
    fn in_turn(&self, turn: u64) -> Self {
        if self.turn == Some(turn) {
            *self
        } else {
            Self {
                turn: Some(turn),
                ..Self::default()
            }
        }
    }
    /// Nothing written in `turn` yet.
    pub(crate) fn idle(&self, turn: u64) -> bool {
        self.in_turn(turn).end_us == 0
    }
    /// `bytes` checked at `phase_us` of `turn`. The write's first UART bit
    /// leaves between `phase_us` and WRITE_LATENCY_MS later. It surely joins
    /// the open packet when even its latest start is within S6 of the open
    /// packet's earliest last bit, and surely starts a packet of its own when
    /// even its earliest start is S6 past the latest; in between both
    /// readings are placed and the later end counts.
    pub(crate) fn place(&self, turn: u64, phase_us: u64, bytes: u64) -> Placement {
        let c = self.in_turn(turn);
        let latest = phase_us + WRITE_LATENCY_MS * 1000;
        let break_us = SERIAL_BREAK_MS * 1000;
        let setup_us = PHY.setup_max_us();
        let may_join = c.packet_bytes > 0 && phase_us < c.uart_end_us + break_us;
        let must_join = may_join && latest < c.uart_end_min_us + break_us;
        // A packet of its own, after everything written before.
        let own = (latest + uart_us(bytes) + break_us).max(c.end_us) + setup_us + air_us(bytes);
        let joined = if may_join {
            (latest.max(c.uart_end_us) + uart_us(bytes) + break_us).max(c.before_us)
                + setup_us
                + air_us(c.packet_bytes + bytes)
        } else {
            0
        };
        Placement {
            end_us: if must_join { joined } else { own.max(joined) },
            joins: may_join,
            packet_extends: may_join && c.packet_extends,
            must_join,
        }
    }
    /// Records `bytes` written at `phase_us` of `turn`.
    pub(crate) fn note(&mut self, turn: u64, phase_us: u64, bytes: u64, shared_deadline_ms: u64) {
        let placed = self.place(turn, phase_us, bytes);
        let mut c = self.in_turn(turn);
        let latest = phase_us + WRITE_LATENCY_MS * 1000;
        if placed.joins {
            // Joined for sure, or maybe: then the packet may also have closed
            // before this write, so what joins it later goes after all of
            // the air bounded so far (the larger packet and the later start
            // are both kept: an upper bound either way).
            if !placed.must_join {
                c.before_us = c.end_us;
            }
            c.packet_bytes += bytes;
            c.uart_end_min_us = phase_us.max(c.uart_end_min_us) + uart_us(bytes);
            c.uart_end_us = latest.max(c.uart_end_us) + uart_us(bytes);
        } else {
            c.before_us = c.end_us;
            c.packet_bytes = bytes;
            c.uart_end_min_us = phase_us + uart_us(bytes);
            c.uart_end_us = latest + uart_us(bytes);
            c.packet_extends = false;
        }
        c.end_us = c.end_us.max(placed.end_us);
        c.packet_extends |= placed.end_us > shared_deadline_ms * 1000;
        *self = c;
    }
    /// Whether `bytes` checked at `phase_ms` of `turn` fit `window`: they end
    /// on air by its deadline, and air past the shared deadline (the station
    /// with no RRLS heard) is only in a modem packet that ends there anyway,
    /// so an RRLS the station has not heard can cost it only that packet.
    pub(crate) fn fits(&self, turn: u64, phase_ms: u64, bytes: u64, window: Window) -> bool {
        if phase_ms < window.open_ms {
            return false;
        }
        let placed = self.place(turn, phase_ms * 1000, bytes);
        let shared_us = shared_deadline_ms(window.owner) * 1000;
        placed.end_us <= window.deadline_ms * 1000
            && (placed.end_us <= shared_us || !placed.joins || placed.packet_extends)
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
/// (turn index, ms into the turn) at network ms `net`, on the plan in use.
pub(crate) fn turn_phase(net: u64) -> (u64, u64) {
    turn_plan().turn_phase(net)
}

// --- RF's beacon and the lock ---------------------------------------------

/// RF's per-turn beacon. Version 1 (link version 1): a UART command frame
/// `52 42 01 seq flags state`. Version 2 (link version 2, design 4.4): a B6
/// link frame from node 0, `52 42 02 seq flags table` and the CRC32-LE of
/// those 6 bytes; it carries no flight state and no Aborted flag (rows L10,
/// A9: nothing may stop ABORT repeats from the beacon).
pub(crate) const BEACON_MAGIC: [u8; 2] = [0x52, 0x42];
pub(crate) const BEACON_VERSION: u8 = 1;
pub(crate) const BEACON_V2_BYTES: usize = 10;
/// Flags: bit 0 RF's turns follow the grid. Version 1 only: bit 1 RF's
/// flight state reads Aborted (informational: the Abort is confirmed from
/// the AV-bay boards' own reports, see air_turn::abort_sticky_owed).
/// Version 2: bit 1 a radio profile commit is pending (LR2021; unused here).
pub(crate) const BEACON_FLAG_LOCKED: u8 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Beacon {
    pub turn_seq: u8,
    pub flags: u8,
    /// Version 1: RF's cached flight state, 0xFF when it holds none. Never
    /// read by the ground (and gone in version 2).
    pub flight_state: Option<u8>,
    /// Version 2: bitmap of the link nodes RF hears (bit n = node n).
    pub heard_nodes: Option<u8>,
}
/// RF's beacon of the link version in use, if `payload` is one.
pub(crate) fn parse_beacon(payload: &[u8]) -> Option<Beacon> {
    parse_beacon_version(payload, turn_plan().beacon_version)
}
pub(crate) fn parse_beacon_version(payload: &[u8], version: u8) -> Option<Beacon> {
    if payload.len() < 3 || payload[..2] != BEACON_MAGIC || payload[2] != version {
        return None;
    }
    match version {
        1 if payload.len() >= 6 => Some(Beacon {
            turn_seq: payload[3],
            flags: payload[4],
            flight_state: Some(payload[5]),
            heard_nodes: None,
        }),
        2 if payload.len() == BEACON_V2_BYTES
            && crc32fast::hash(&payload[..6])
                == u32::from_le_bytes(payload[6..10].try_into().ok()?) =>
        {
            Some(Beacon {
                turn_seq: payload[3],
                flags: payload[4],
                flight_state: None,
                heard_nodes: Some(payload[5]),
            })
        }
        _ => None,
    }
}
/// RF's beacon in a heard frame received as a command (`command`) or data
/// frame: on link version 2 only a link-own frame (B6) carries it.
pub(crate) fn heard_beacon(payload: &[u8], command: bool) -> Option<Beacon> {
    if command || turn_plan().version == LinkVersion::V1 {
        parse_beacon(payload)
    } else {
        None
    }
}
/// A version 2 beacon's bytes (tests and the simulator's RF model).
#[cfg(test)]
pub(crate) fn beacon_v2_bytes(turn_seq: u8, flags: u8, heard_nodes: u8) -> Vec<u8> {
    let mut v = vec![
        BEACON_MAGIC[0],
        BEACON_MAGIC[1],
        2,
        turn_seq,
        flags,
        heard_nodes,
    ];
    let crc = crc32fast::hash(&v);
    v.extend_from_slice(&crc.to_le_bytes());
    v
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
    /// RF's link to this node, from the beacons it heard (one per turn).
    pub(crate) rf_link: mac_policy::LinkMetric,
}
impl GridLock {
    pub(crate) fn note_beacon(&mut self, local: u64, beacon: Beacon) {
        self.last_beacon = Some((local, beacon));
        self.rf_link
            .note_probe_over(beacon.turn_seq, turn_plan().link_metric_ewma_turns);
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
    rf_link: mac_policy::LinkMetric::NEW,
});
/// The slot rules are on by default (GS and RRLS processes);
/// `GS_RADIO_SLOTS=0` turns them off as a fallback. Off, a locked grid
/// changes nothing on the ground: the heard-gap rules apply, with the sticky
/// Abort copies and the first Abort write out of turn as before the grid.
/// Unit tests see them on only on a thread that locked a grid, so the
/// heard-gap tests keep their rules.
pub(crate) fn slots_enabled() -> bool {
    #[cfg(test)]
    {
        TEST_GRID_OFFSET.with(|offset| offset.get()).is_some()
    }
    #[cfg(not(test))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| slots_enabled_by(std::env::var("GS_RADIO_SLOTS").ok().as_deref()))
    }
}
/// `GS_RADIO_SLOTS` turns the slot rules off only when it reads 0 (or off,
/// false, no).
pub(crate) fn slots_enabled_by(value: Option<&str>) -> bool {
    !value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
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
#[cfg(test)]
pub(crate) fn note_heard(payload: &[u8], av_bay: bool, local: u64) {
    note_heard_link(payload, av_bay, local, true);
}
/// `note_heard` for a frame received as a command (`command`) or data frame.
/// On link version 2 RF's beacon is a link-own frame (B6, a command frame
/// in version 1's terms): a SEDSnet frame (B5) is never taken for one.
pub(crate) fn note_heard_link(payload: &[u8], av_bay: bool, local: u64, command: bool) {
    let beacon = heard_beacon(payload, command);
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

// --- Who else writes, and the station's owed Abort --------------------------

/// Local ms (+1) when this station last heard an RRLS frame; 0 = never.
static RRLS_HEARD_AT: AtomicU64 = AtomicU64::new(0);
/// A frame from an RRLS was heard at local ms `local`.
pub(crate) fn note_rrls_heard(local: u64) {
    if RRLS_HEARD_AT.swap(local + 1, Ordering::AcqRel) == 0 {
        log::info!("radio slot grid: an RRLS is heard; the station keeps its slot clear");
    }
}
/// The station's window may run on into the RRLS's slot: no RRLS frame heard
/// for RRLS_ABSENT_HOLD_MS (and never, in a process that is itself an RRLS,
/// which does not use the station's window).
pub(crate) fn rrls_absent(local: u64) -> bool {
    match RRLS_HEARD_AT.load(Ordering::Acquire) {
        0 => true,
        at => local.saturating_sub(at - 1) >= RRLS_ABSENT_HOLD_MS,
    }
}
/// Grid turn (+1) in which this station last wrote an Abort-critical frame
/// (ABORT, a copy of it, or the Abort's FLIGHT_STATE=15); 0 = none.
static ABORT_WRITTEN_TURN: AtomicU64 = AtomicU64::new(0);
/// An Abort-critical write went out at local ms `local`.
pub(crate) fn note_abort_written(local: u64) {
    if let Some((turn, _)) = grid_now(local) {
        ABORT_WRITTEN_TURN.store(turn + 1, Ordering::Release);
    }
}
/// Whether this station already wrote an Abort-critical frame in `turn`.
pub(crate) fn abort_written_in(turn: u64) -> bool {
    ABORT_WRITTEN_TURN.load(Ordering::Acquire) == turn + 1
}

/// The writer's answer to a write no window of the link can carry (link
/// version 2, row A4). The radio worker drops such a write once and moves
/// on; it is never retried. Never returned for an Abort-critical write.
#[derive(Debug)]
pub(crate) struct SizeRefused {
    pub bytes: u64,
    pub largest: u64,
}
impl std::fmt::Display for SizeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a {} B write is larger than any radio window of this link carries ({} B)",
            self.bytes, self.largest
        )
    }
}
impl std::error::Error for SizeRefused {}
/// `error` is the writer's size refusal (`SizeRefused`).
pub(crate) fn is_size_refusal(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<SizeRefused>().is_some()
}
/// Writes refused for size (link version 2, `note_size_refusal`).
static SIZE_REFUSALS: AtomicU64 = AtomicU64::new(0);
/// A write of `bytes` that no window of `owner` can ever carry (`largest`
/// bytes at most) was refused and dropped instead of overrunning the slot
/// (row A4). Called once per write: the write is not retried. Logged
/// loudly: the plan's budgets say this never happens. Never an
/// Abort-critical write.
/// An Abort-critical write too large to end by the shared deadline even
/// from its window's opening is being written anyway, late (a manual ABORT
/// always goes through; no shipped ABORT is this large, see
/// `V2_ABORT_PAIR_MAX_BYTES`).
pub(crate) fn note_late_abort_write(owner: SlotOwner, bytes: u64, largest: u64) {
    LATE_ABORT_WRITES.fetch_add(1, Ordering::AcqRel);
    log::error!(
        "radio slot grid: an Abort-critical write of {bytes} B of the {owner:?} is larger than its safety window ({largest} B) and is sent late"
    );
}
static LATE_ABORT_WRITES: AtomicU64 = AtomicU64::new(0);
/// Abort-critical writes sent late (`note_late_abort_write`).
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn late_abort_writes_for_test() -> u64 {
    LATE_ABORT_WRITES.load(Ordering::Acquire)
}
pub(crate) fn note_size_refusal(owner: SlotOwner, bytes: u64, largest: u64) {
    SIZE_REFUSALS.fetch_add(1, Ordering::AcqRel);
    log::error!(
        "radio slot grid: dropped a {bytes} B write of the {owner:?}: its window carries at most {largest} B"
    );
}
// --- Abort size against its budget (diagnostic only) --------------------------

/// Safety-slot writes longer than the budget the slot admitted them by
/// (`abort_bytes`), since the process started.
static OVER_BUDGET_WRITES: AtomicU64 = AtomicU64::new(0);
/// Local ms (+1) of the last over-budget log line; 0 = none yet.
static OVER_BUDGET_LOGGED_AT: AtomicU64 = AtomicU64::new(0);
/// At most one over-budget log line per this long (every write is counted).
pub(crate) const OVER_BUDGET_LOG_EVERY_MS: u64 = 10_000;
/// The budget a safety-slot write of `bytes` by `owner` exceeds, if any.
pub(crate) fn over_budget(owner: SlotOwner, bytes: u64) -> Option<u64> {
    let budget = abort_bytes(owner);
    if bytes > budget { Some(budget) } else { None }
}
/// Safety-slot writes over budget so far.
#[cfg(test)]
pub(crate) fn over_budget_writes() -> u64 {
    OVER_BUDGET_WRITES.load(Ordering::Acquire)
}
/// Whether an over-budget write at local ms `local` is logged, the last line
/// having gone at `last` (+1; 0 = none): the first one, then at most one per
/// OVER_BUDGET_LOG_EVERY_MS.
pub(crate) const fn over_budget_log_due_after(last: u64, local: u64) -> bool {
    last == 0 || local.saturating_sub(last - 1) >= OVER_BUDGET_LOG_EVERY_MS
}
fn over_budget_log_due(local: u64) -> bool {
    let last = OVER_BUDGET_LOGGED_AT.load(Ordering::Acquire);
    over_budget_log_due_after(last, local)
        && OVER_BUDGET_LOGGED_AT
            .compare_exchange(last, local + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}
/// An Abort-critical write of `bytes` (the whole UART write: every RR frame
/// and its UART header) admitted in `owner`'s safety slot, checked at
/// `phase_ms` of the turn (local ms `local`). Admission sized it by
/// `abort_bytes(owner)`, not by its length: a longer write is counted and
/// logged loudly (rate-limited) with its write span against the window's
/// deadline. Diagnostic only: nothing about what is sent, or when, changes.
/// Returns whether the write was over budget.
pub(crate) fn note_safety_write(owner: SlotOwner, phase_ms: u64, bytes: u64, local: u64) -> bool {
    let Some(budget) = over_budget(owner, bytes) else {
        return false;
    };
    let count = OVER_BUDGET_WRITES.fetch_add(1, Ordering::AcqRel) + 1;
    if over_budget_log_due(local) {
        let deadline_ms = shared_deadline_ms(owner);
        let span_us = write_span_us(bytes);
        let end_us = phase_ms * 1000 + span_us;
        log::error!(
            "radio safety slot: {owner:?} Abort write of {bytes} B exceeds its {budget} B budget; \
             write span {span_us} us, checked at {phase_ms} ms of the turn its air ends by \
             {end_us} us (deadline {deadline_ms} ms, {}); {count} over-budget safety-slot \
             write(s) since start (docs/backend/radio-slot-grid.md)",
            if end_us <= deadline_ms * 1000 {
                "in time"
            } else {
                "LATE"
            }
        );
    }
    true
}

// --- Link metric and status ---------------------------------------------------

/// The radio side the station's router uses for the AV bay, for the link
/// estimate below.
static RADIO_SIDE: std::sync::OnceLock<sedsnet::router::RouterSideId> = std::sync::OnceLock::new();
pub(crate) fn set_radio_side(side: sedsnet::router::RouterSideId) {
    let _ = RADIO_SIDE.set(side);
}
pub(crate) fn radio_side() -> Option<sedsnet::router::RouterSideId> {
    RADIO_SIDE.get().copied()
}
/// The frame the link estimate is stated for.
const LINK_ESTIMATE_BYTES: u64 = 100;
/// The latest check in `window` at which a write of `bytes` into an idle
/// modem still ends on air by its deadline (ms into the turn).
const fn latest_check_ms(window: Window, bytes: u64) -> u64 {
    let span = write_span_us(bytes);
    let deadline = window.deadline_ms * 1000;
    if deadline < span + window.open_ms * 1000 {
        window.open_ms
    } else {
        (deadline - span) / 1000
    }
}
/// The station's link toward RF as the window plan gives it: (bytes per
/// second, one-way latency in us) for a link with every frame delivered.
/// `alone`: no RRLS heard, so four of every JOIN_TURN_EVERY turns run on to
/// STATION_ALONE_DEADLINE_MS. The rate is what one write into an idle modem
/// at the window's opening carries per turn (window_capacity), averaged over
/// the turns; the latency is the mean wait of a frame queued at a random
/// moment for a check at which a 100 B write still fits (a window of W ms
/// per period P: (P - W)^2 / 2P), plus that write's span to the end of its
/// air.
pub(crate) fn window_link_estimate(alone: bool) -> (u64, u64) {
    turn_plan().window_link_estimate(alone)
}
impl TurnPlan {
    /// `window_link_estimate` for this plan.
    pub(crate) const fn window_link_estimate(&self, alone: bool) -> (u64, u64) {
        let period = self.grid.period_ms;
        let turns = if alone { self.join_turn_every } else { 1 };
        let mut bytes = 0;
        let mut wait_us = 0;
        let mut turn = 0;
        while turn < turns {
            let w = self.window(SlotOwner::Station, turn, alone);
            bytes += window_capacity(w);
            let open_ms = latest_check_ms(w, LINK_ESTIMATE_BYTES) - w.open_ms;
            let closed_us = (period - open_ms) * 1000;
            wait_us += closed_us * closed_us / (2 * period * 1000);
            turn += 1;
        }
        (
            bytes * 1000 / (period * turns),
            wait_us / turns + write_span_us(LINK_ESTIMATE_BYTES),
        )
    }
}
/// The declared estimate for RF's link quality `etx` (expected transmissions
/// per delivered frame, from RF's beacons): the rate divided by it, and a
/// turn of latency for each expected retransmission.
pub(crate) fn link_estimate(alone: bool, etx: f64) -> (u64, u32) {
    let (rate, latency_us) = window_link_estimate(alone);
    let etx = if etx.is_finite() {
        etx.clamp(1.0, 100.0)
    } else {
        1.0
    };
    let rate = ((rate as f64) / etx).round().max(1.0) as u64;
    let latency = latency_us as f64 + (etx - 1.0) * (turn_plan().grid.period_ms * 1000) as f64;
    (rate, latency.round().min(f64::from(u32::MAX)) as u32)
}
/// The plan and link quality last declared (alone, etx).
static DECLARED: std::sync::Mutex<Option<(bool, f64)>> = std::sync::Mutex::new(None);
/// Declares the radio side's link estimate (SEDSnet 9
/// `set_side_link_estimate`) for the window plan and RF's link quality.
pub(crate) fn declare_link_estimate(
    router: &sedsnet::router::Router,
    alone: bool,
    etx: f64,
) -> sedsnet::TelemetryResult<()> {
    let Some(side) = RADIO_SIDE.get().copied() else {
        return Ok(());
    };
    let (rate, latency_us) = link_estimate(alone, etx);
    router.set_side_link_estimate(side, rate, latency_us)?;
    *DECLARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((alone, etx));
    Ok(())
}
/// Whether the declared estimate is out of date: the plan changed, or RF's
/// link quality moved by more than a tenth since it was declared.
pub(crate) fn link_estimate_stale(declared: Option<(bool, f64)>, alone: bool, etx: f64) -> bool {
    declared.is_none_or(|(was_alone, was_etx)| {
        was_alone != alone || (etx - was_etx).abs() > was_etx * 0.1
    })
}
/// Once a second, keep the radio side's declared estimate on the plan in use
/// (an RRLS heard or gone changes the station's window) and on RF's link
/// quality (ETX from its beacons), so route selection weighs the radio by
/// airtime, as 802.11s weighs mesh links. Declared only when it changed.
pub(crate) fn note_link_estimate(router: &sedsnet::router::Router, local: u64) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    if RADIO_SIDE.get().is_none() {
        return;
    }
    let last = LAST.load(Ordering::Acquire);
    if last != 0 && local.saturating_sub(last) < 1_000 {
        return;
    }
    LAST.store(local.max(1), Ordering::Release);
    let etx = GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .rf_link
        .etx()
        .unwrap_or(1.0);
    let alone = rrls_absent(local);
    let declared = *DECLARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if link_estimate_stale(declared, alone, etx) {
        let _ = declare_link_estimate(router, alone, etx);
    }
    trace_fec(local);
}
/// Simulator trace (GS_SIM_TRACE_RELIABLE): the radio's FEC counters every
/// 5 s, so a full-bay run shows repairs written, dropped and decoded.
fn trace_fec(local: u64) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(0);
    if !*ENABLED.get_or_init(|| std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()) {
        return;
    }
    let last = LAST.load(Ordering::Acquire);
    if last != 0 && local.saturating_sub(last) < 5_000 {
        return;
    }
    LAST.store(local.max(1), Ordering::Release);
    if let Some(fec) = super::radio_fec::status() {
        log::info!(
            "full-bay radio FEC grid_locked={} {fec:?}",
            mesh_status().grid_locked
        );
    }
}

/// The MAC's state for the radio link statistics route.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct MeshStatus {
    pub slots_enabled: bool,
    pub grid_locked: bool,
    pub phy: &'static str,
    /// The radio link version in use ("v1" or "v2", profile
    /// `transport.link_version`).
    pub link_version: LinkVersion,
    pub turn_period_ms: u64,
    pub station_open_ms: u64,
    pub station_deadline_ms: u64,
    pub station_alone_deadline_ms: u64,
    pub rrls_open_ms: u64,
    pub rrls_deadline_ms: u64,
    /// The Abort pair budget and the RRLS slot's bytes of this plan.
    pub abort_pair_budget_bytes: u64,
    pub rrls_slot_bytes: u64,
    /// Writes refused because no window of this link can ever carry them
    /// (link version 2; version 1 lets them run past the deadline).
    pub size_refusals: u64,
    /// No RRLS heard for RRLS_ABSENT_HOLD_MS: the station may use the RRLS's
    /// part of the turn.
    pub rrls_absent: bool,
    pub rrls_heard_age_ms: Option<u64>,
    /// RF's beacons this node heard (delivery ratio, ETX), and the expected
    /// air time of a 100 B frame on that link.
    pub rf_beacon_delivery: Option<f64>,
    pub rf_link_etx: Option<f64>,
    pub airtime_cost_100b_us: Option<u64>,
    /// AV-bay frames heard where the plan says RF is quiet.
    pub off_grid_frames: u64,
    /// The radio side's declared link estimate (SEDSnet path scheduling):
    /// the window plan's bytes per second over RF's ETX, and its one-way
    /// latency.
    pub link_estimate_bytes_per_s: Option<u64>,
    pub link_estimate_latency_us: Option<u32>,
    /// Packet FEC on the radio side (radio_fec); None before the router is up.
    pub fec: Option<super::radio_fec::FecStatus>,
}
pub(crate) fn mesh_status() -> MeshStatus {
    let plan = turn_plan();
    let local = local_ms(Instant::now(), crate::simulation_clock_ms());
    let lock = GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let heard = RRLS_HEARD_AT.load(Ordering::Acquire);
    let declared = DECLARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map(|(alone, etx)| link_estimate(alone, etx));
    MeshStatus {
        slots_enabled: slots_enabled(),
        grid_locked: network_ms(local).is_some() && lock.locked(local),
        phy: PHY.name,
        link_version: plan.version,
        turn_period_ms: plan.grid.period_ms,
        station_open_ms: plan.plan.station_open_ms,
        station_deadline_ms: plan.plan.station_deadline_ms,
        station_alone_deadline_ms: plan.plan.station_alone_deadline_ms,
        rrls_open_ms: plan.plan.rrls_open_ms,
        rrls_deadline_ms: plan.plan.rrls_deadline_ms,
        abort_pair_budget_bytes: plan.grid.abort_pair_bytes,
        rrls_slot_bytes: plan.grid.rrls_slot_bytes,
        size_refusals: SIZE_REFUSALS.load(Ordering::Acquire),
        rrls_absent: rrls_absent(local),
        rrls_heard_age_ms: (heard != 0).then(|| local.saturating_sub(heard - 1)),
        rf_beacon_delivery: lock.rf_link.delivery(),
        rf_link_etx: lock.rf_link.etx(),
        airtime_cost_100b_us: lock.rf_link.airtime_cost_us(PHY, 100),
        off_grid_frames: lock.off_grid_total,
        link_estimate_bytes_per_s: declared.map(|(rate, _)| rate),
        link_estimate_latency_us: declared.map(|(_, latency)| latency),
        fec: super::radio_fec::status(),
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *GRID_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = GridLock::default();
    NET_VALID.store(false, Ordering::Release);
    NET_SAMPLED_AT.store(u64::MAX, Ordering::Release);
    RRLS_HEARD_AT.store(0, Ordering::Release);
    ABORT_WRITTEN_TURN.store(0, Ordering::Release);
    SIZE_REFUSALS.store(0, Ordering::Release);
}

#[cfg(test)]
#[path = "slot_grid_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "slot_grid_v2_tests.rs"]
mod v2_tests;
