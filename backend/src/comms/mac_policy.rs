//! Radio-independent MAC policy for the AV-bay radio network (docs/backend/
//! radio-slot-grid.md "MAC policy"). The rocket's RF board, the station and
//! a standby RRLS share one channel on a turn grid locked to SEDSnet network
//! time. This module holds what does not depend on the radio:
//!
//! - the turn plan (`plan`): who may be on air when, derived from a radio's
//!   timing (`Phy`) and the grid's error budgets (`Grid`), with contention-free
//!   time for the Abort and reuse of an absent node's time;
//! - the link metric (`LinkMetric`): an airtime-aware expected transmission
//!   count (ETX) from per-turn probes, the way 802.11s HWMP weighs a link by
//!   its airtime cost rather than by hop count.
//!
//! A radio backend is a `Phy` value: `RFD900X_ASYNC` today (a transparent
//! modem behind a UART). A packet radio driven over SPI (the planned LR2021
//! front end) is another `Phy`: no UART time and no serial break, its own air
//! rate, framing and TX ramp; the plan and the metric need no change. RF's
//! side of the plan (turn period, its write window, its latest air end and
//! the beacon) is mirrored in RFBoard26 `radio_turn_grid.h` / `radio.c`.

/// A radio's timing, as the MAC sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Phy {
    pub name: &'static str,
    /// Host-to-radio UART rate (8N1); 0 for a radio the host loads directly
    /// (no serialisation before the air).
    pub uart_baud: u64,
    /// On-air bit rate.
    pub air_bps: u64,
    /// Per-air-packet framing (preamble, sync, header, CRC), bytes.
    pub framing_bytes: u64,
    /// Longest air packet payload; longer writes go as several packets.
    pub max_packet_bytes: u64,
    /// Serial silence that closes a packet (RFD ASYNC S6); 0 when the host
    /// hands the radio whole packets.
    pub packet_close_ms: u64,
    /// TX setup (ramp, synthesiser) before each air packet: minimum and
    /// jitter, ms.
    pub tx_setup_min_ms: u64,
    pub tx_setup_jitter_ms: u64,
}
/// RFD900x in ASYNC mode, the shipped profile: 115200 baud UART, 64 kbit/s
/// air, S6 = 10 ms, TX setup 4 ms + 0..3 ms (RFD900x2 ASYNC 4.03 bench,
/// 2026-11-10), 20 B framing, 252 B packets (SiK MAX_PACKET_LENGTH).
pub(crate) const RFD900X_ASYNC: Phy = Phy {
    name: "RFD900x ASYNC",
    uart_baud: 115_200,
    air_bps: 64_000,
    framing_bytes: 20,
    max_packet_bytes: 252,
    packet_close_ms: 10,
    tx_setup_min_ms: 4,
    tx_setup_jitter_ms: 3,
};
impl Phy {
    /// Host-to-radio time of `bytes`, us.
    pub(crate) const fn host_us(&self, bytes: u64) -> u64 {
        if self.uart_baud == 0 {
            0
        } else {
            (bytes * 10_000_000).div_ceil(self.uart_baud)
        }
    }
    /// Air time of `bytes` sent as one run of packets, us: payload, each
    /// packet's framing, and the setup between packets.
    pub(crate) const fn air_us(&self, bytes: u64) -> u64 {
        let packets = if bytes == 0 {
            1
        } else {
            bytes.div_ceil(self.max_packet_bytes)
        };
        ((bytes + packets * self.framing_bytes) * 8_000_000).div_ceil(self.air_bps)
            + (packets - 1) * self.setup_max_us()
    }
    pub(crate) const fn setup_max_us(&self) -> u64 {
        (self.tx_setup_min_ms + self.tx_setup_jitter_ms) * 1000
    }
    /// From a packet's last host byte to its air, at the latest, us.
    pub(crate) const fn close_us(&self) -> u64 {
        self.packet_close_ms * 1000 + self.setup_max_us()
    }
    /// From a packet's last host byte to its air, at the earliest, ms.
    pub(crate) const fn earliest_air_ms(&self) -> u64 {
        self.packet_close_ms + self.tx_setup_min_ms
    }
    /// From the admission check of a write into an idle radio (`latency_ms`
    /// to its first host byte) to the latest end of its air, us.
    pub(crate) const fn write_span_us(&self, bytes: u64, latency_ms: u64) -> u64 {
        latency_ms * 1000 + self.host_us(bytes) + self.close_us() + self.air_us(bytes)
    }
}

/// The turn grid and its error budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Grid {
    pub period_ms: u64,
    /// RF's air ends by this (its burst at its write-window limit).
    pub rf_air_end_ms: u64,
    /// Network-time error of each follower against the station.
    pub time_error_ms: u64,
    /// Admission check to first host byte (clock grain + host latency).
    pub write_latency_ms: u64,
    /// Spare between neighbouring air.
    pub margin_ms: u64,
    /// The RRLS's slot holds this (its ABORT repeat or HEALTH).
    pub rrls_slot_bytes: u64,
    /// The station's Abort pair budget.
    pub abort_pair_bytes: u64,
}
/// Where each node may be on air in a turn (ms after the boundary, on the
/// writer's clock).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// RF's next turn: its earliest air on the station's clock.
    pub rf_next_air_ms: u64,
    /// The station's window opens (its earliest air follows RF's latest).
    pub station_open_ms: u64,
    /// The station's air ends before the RRLS's earliest.
    pub station_deadline_ms: u64,
    /// With no RRLS, the station's air ends before RF's next.
    pub station_alone_deadline_ms: u64,
    /// The RRLS's slot: opens so its bytes end by its deadline.
    pub rrls_open_ms: u64,
    pub rrls_deadline_ms: u64,
    /// The latest check at which the station's Abort pair still ends by
    /// station_deadline_ms: until then an owed Abort goes first.
    pub abort_latest_open_ms: u64,
}
const fn latest_open_ms(phy: Phy, grid: Grid, bytes: u64, deadline_ms: u64) -> u64 {
    (deadline_ms * 1000 - phy.write_span_us(bytes, grid.write_latency_ms)) / 1000
}
/// The turn plan for `phy` on `grid`. Order: RF, the station (the Abort
/// first), the RRLS last, so an RRLS that hears the station's Abort copy
/// repeats it in the same turn.
pub(crate) const fn plan(phy: Phy, grid: Grid) -> Plan {
    let err = grid.time_error_ms;
    let rf_next_air_ms = grid.period_ms + phy.earliest_air_ms() - err;
    let station_open_ms = grid.rf_air_end_ms + err + grid.margin_ms - phy.earliest_air_ms();
    let rrls_deadline_ms = rf_next_air_ms - grid.margin_ms - err;
    let rrls_open_ms = latest_open_ms(phy, grid, grid.rrls_slot_bytes, rrls_deadline_ms);
    let station_deadline_ms = rrls_open_ms + phy.earliest_air_ms() - err - grid.margin_ms;
    Plan {
        rf_next_air_ms,
        station_open_ms,
        station_deadline_ms,
        station_alone_deadline_ms: rf_next_air_ms - grid.margin_ms,
        rrls_open_ms,
        rrls_deadline_ms,
        abort_latest_open_ms: latest_open_ms(phy, grid, grid.abort_pair_bytes, station_deadline_ms),
    }
}

/// Airtime-aware link metric from per-turn probes. RF leads every grid turn
/// with a beacon carrying the turn's sequence number, so a ground node
/// counts the beacons it missed: the forward delivery ratio of RF's link to
/// it, measured every 200 ms with no extra air (802.11s and ETX use probes
/// sent for the purpose). The airtime cost of a frame is its air time times
/// the expected transmissions (ETX = 1 / delivery).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LinkMetric {
    last_seq: Option<u8>,
    /// Delivery ratio, exponentially weighted over about EWMA_TURNS turns.
    delivery: f64,
    /// Probes seen since the metric started (heard and missed).
    probes: u64,
}
/// The metric's memory, in turns (about 6 s at 200 ms; link version 2 uses
/// 26 turns of 250 ms, slot_grid::PLAN_V2).
pub(crate) const LINK_METRIC_EWMA_TURNS: f64 = 32.0;
impl LinkMetric {
    pub(crate) const NEW: LinkMetric = LinkMetric {
        last_seq: None,
        delivery: 0.0,
        probes: 0,
    };
    /// A probe with sequence `seq` (mod 256) heard: the turns since the last
    /// one were missed.
    #[cfg(test)]
    pub(crate) fn note_probe(&mut self, seq: u8) {
        self.note_probe_over(seq, LINK_METRIC_EWMA_TURNS);
    }
    /// `note_probe` with a memory of `ewma_turns` turns (the link version's).
    pub(crate) fn note_probe_over(&mut self, seq: u8, ewma_turns: f64) {
        let missed = self
            .last_seq
            .map_or(0, |last| u64::from(seq.wrapping_sub(last).wrapping_sub(1)));
        // A gap longer than the window says more about the link than the
        // window can hold: count it as fully lost, at most one window long.
        let missed = missed.min(ewma_turns as u64 * 2);
        let alpha = 1.0 / ewma_turns;
        if self.probes == 0 {
            self.delivery = 1.0;
        }
        for _ in 0..missed {
            self.delivery *= 1.0 - alpha;
        }
        self.delivery = self.delivery * (1.0 - alpha) + alpha;
        self.probes += missed + 1;
        self.last_seq = Some(seq);
    }
    /// Delivery ratio, None before the first probe.
    pub(crate) fn delivery(&self) -> Option<f64> {
        (self.probes > 0).then_some(self.delivery)
    }
    /// Expected transmissions per delivered frame (at least 1).
    pub(crate) fn etx(&self) -> Option<f64> {
        self.delivery().map(|d| 1.0 / d.max(0.01))
    }
    /// Expected air time to deliver `bytes` once on `phy`, us.
    pub(crate) fn airtime_cost_us(&self, phy: Phy, bytes: u64) -> Option<u64> {
        self.etx()
            .map(|etx| (phy.air_us(bytes) as f64 * etx).ceil() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_keeps_its_guards_for_any_radio_timing() {
        // The plan follows the radio's timing: the RFD backend and a packet
        // radio the host loads directly (no UART time, no serial break;
        // illustrative timing, not a measured LR2021 profile).
        let packet_radio = Phy {
            name: "packet radio (illustrative)",
            uart_baud: 0,
            packet_close_ms: 0,
            ..RFD900X_ASYNC
        };
        assert_eq!(packet_radio.host_us(100), 0);
        let grid = Grid {
            period_ms: 200,
            rf_air_end_ms: 115,
            time_error_ms: 4,
            write_latency_ms: 2,
            margin_ms: 1,
            rrls_slot_bytes: 80,
            abort_pair_bytes: 120,
        };
        for phy in [RFD900X_ASYNC, packet_radio] {
            let p = plan(phy, grid);
            let earliest = phy.earliest_air_ms();
            let (err, margin) = (grid.time_error_ms, grid.margin_ms);
            assert!(p.station_open_ms + earliest >= grid.rf_air_end_ms + err + margin);
            assert!(p.station_deadline_ms + margin <= p.rrls_open_ms + earliest - err);
            assert!(p.rrls_deadline_ms + err + margin <= p.rf_next_air_ms);
            assert!(p.station_alone_deadline_ms + margin <= p.rf_next_air_ms);
            assert!(p.rrls_open_ms * 1000 + phy.write_span_us(80, 2) <= p.rrls_deadline_ms * 1000);
            assert!(
                p.abort_latest_open_ms * 1000 + phy.write_span_us(120, 2)
                    <= p.station_deadline_ms * 1000
            );
            assert!(p.abort_latest_open_ms > p.station_open_ms, "{}", phy.name);
        }
    }

    #[test]
    fn etx_follows_missed_probes() {
        let mut m = LinkMetric::default();
        assert_eq!(m.etx(), None);
        for seq in 0..=100u8 {
            m.note_probe(seq);
        }
        assert!((m.etx().unwrap() - 1.0).abs() < 1e-9, "every probe heard");
        // Every other probe lost for a while: ETX heads for 2.
        let mut seq = 100u8;
        for _ in 0..200 {
            seq = seq.wrapping_add(2);
            m.note_probe(seq);
        }
        let etx = m.etx().unwrap();
        assert!((1.8..2.2).contains(&etx), "{etx}");
        // A frame's airtime cost scales with it.
        let air = RFD900X_ASYNC.air_us(100);
        let cost = m.airtime_cost_us(RFD900X_ASYNC, 100).unwrap();
        assert!(
            cost >= air * 18 / 10 && cost <= air * 22 / 10,
            "{cost} vs {air}"
        );
        // Sequence wrap is not a loss.
        let mut m = LinkMetric::default();
        m.note_probe(254);
        m.note_probe(255);
        m.note_probe(0);
        assert!((m.etx().unwrap() - 1.0).abs() < 1e-9);
    }
}
