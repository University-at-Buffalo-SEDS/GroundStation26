//! Packet FEC on the station's radio link (SEDSnet 9 `fec`, docs/backend/
//! radio-slot-grid.md "FEC in the window budget").
//!
//! The radio side runs `FecParams::RADIO`: k = 2, r = 1 (one XOR repair per
//! two frames), a partial block closes after 400 ms, adaptive (no repairs
//! below 2 % measured loss but a probe now and then, back on at 3 %). On a
//! compact-bundle side the router does not protect what the writer sends, so
//! the station's radio writer does:
//!
//! - every ordinary write on the locked grid (a compact bundle or a single
//!   SDK frame: no Abort-critical write, no receipt/command-contract write, no
//!   time sync frame) is protected with `fec_protect_frame` once it is
//!   written; the repairs it completes are held for the end of the station's
//!   window in that turn (`UartWriteState::fec_hold`).
//! - at the end of the window (the latest check at which the held repairs
//!   still end by its deadline, `Capacity::window_end_turn`) the writer also
//!   closes an overdue partial block (`fec_flush_side`, not forced: only a
//!   block past its 400 ms) and writes the held and overdue repairs in one
//!   UART write: as many as still end on air inside the window behind the
//!   data written in it (`TurnGate::repair_fits`). The rest are dropped; a
//!   repair is never carried into a later turn. Data always takes the window
//!   first: in the rf-mesh model, repairs written right behind the frames
//!   they protect took window time the station's managed-variable writes
//!   needed (p50 +22 ms in flight, +124 ms harsh) for little uplink gain.
//!
//! A repair never delays the Abort: it is never written while an Abort is
//! owed and not yet written this turn, never added to an Abort-critical
//! write, and never closes the station's safety slot (if the Abort pair still
//! fitted before the repair, it still fits after it). Off the grid (heard-gap
//! rules, RRLS relaying, slots off) nothing is protected and no repair is
//! sent; received repairs are always decoded by the router.

use std::sync::atomic::{AtomicU64, Ordering};

/// The repair the end-of-window flush plans for: a repair of a full compact
/// bundle (RADIO_BUNDLE_MAX_BYTES, 160 B, as a k = 2 symbol with its 2 B
/// length, two 2 B tags, the 4 B head and the 4 B CRC: 174 B), in its RR
/// envelope and UART frame. A partial block's repair is its one frame plus
/// the same overhead. Each repair is still checked at its exact size.
pub(crate) const FLUSH_REPAIR_BYTES: usize = super::RADIO_BUNDLE_MAX_BYTES + 2 + 2 * 2 + 4 + 4 + 12;
/// The end-of-window flush runs within this long of the latest check at
/// which a write of FLUSH_REPAIR_BYTES still ends by the window's deadline.
pub(crate) const FLUSH_LEAD_MS: u64 = 12;

/// Writer counters (the router's `fec_side_stats` counts what the encoder
/// emitted; these count what reached the air and what was dropped).
#[derive(Debug, Default)]
pub(crate) struct WriterCounters {
    pub protected_writes: AtomicU64,
    pub repairs_written: AtomicU64,
    pub repair_bytes_written: AtomicU64,
    pub repairs_skipped: AtomicU64,
    pub repair_bytes_skipped: AtomicU64,
    pub flushes: AtomicU64,
}
pub(crate) static COUNTERS: WriterCounters = WriterCounters {
    protected_writes: AtomicU64::new(0),
    repairs_written: AtomicU64::new(0),
    repair_bytes_written: AtomicU64::new(0),
    repairs_skipped: AtomicU64::new(0),
    repair_bytes_skipped: AtomicU64::new(0),
    flushes: AtomicU64::new(0),
};
pub(crate) fn note_written(bytes: usize) {
    COUNTERS.repairs_written.fetch_add(1, Ordering::Relaxed);
    COUNTERS
        .repair_bytes_written
        .fetch_add(bytes as u64, Ordering::Relaxed);
}
pub(crate) fn note_skipped(bytes: usize) {
    COUNTERS.repairs_skipped.fetch_add(1, Ordering::Relaxed);
    COUNTERS
        .repair_bytes_skipped
        .fetch_add(bytes as u64, Ordering::Relaxed);
}

/// The router and radio side FEC runs on: the station router (set at boot)
/// and the side declared with `slot_grid::set_radio_side`, when `side` is it.
fn router_for(
    side: Option<sedsnet::router::RouterSideId>,
) -> Option<(
    &'static sedsnet::router::Router,
    sedsnet::router::RouterSideId,
)> {
    let radio = super::slot_grid::radio_side()?;
    if side != Some(radio) {
        return None;
    }
    crate::telemetry_task::network_time_router().map(|router| (router, radio))
}

/// Whether the writer protects writes on `side` at all.
pub(crate) fn active_on(side: Option<sedsnet::router::RouterSideId>) -> bool {
    router_for(side).is_some_and(|(router, _)| router.fec_enabled())
}

/// A frame the station writes on the radio side: the repairs it completes
/// (none while its block is still open).
pub(crate) fn protect(side: Option<sedsnet::router::RouterSideId>, frame: &[u8]) -> Vec<Vec<u8>> {
    let Some((router, radio)) = router_for(side) else {
        return Vec::new();
    };
    let mut repairs = Vec::new();
    let _ = router.fec_protect_frame(radio, frame, |repair| {
        repairs.push(repair.to_vec());
        Ok(())
    });
    COUNTERS.protected_writes.fetch_add(1, Ordering::Relaxed);
    repairs
}

/// The repairs of an overdue partial block (none when nothing is due).
pub(crate) fn flush_due(side: Option<sedsnet::router::RouterSideId>) -> Vec<Vec<u8>> {
    let Some((router, radio)) = router_for(side) else {
        return Vec::new();
    };
    let mut repairs = Vec::new();
    let _ = router.fec_flush_side(radio, false, |repair| {
        repairs.push(repair.to_vec());
        Ok(())
    });
    if !repairs.is_empty() {
        COUNTERS.flushes.fetch_add(1, Ordering::Relaxed);
    }
    repairs
}

/// Whether an SDK write (its frame, or every record of its bundle) carries a
/// time sync frame. Such a write is not protected: repair bytes behind it in
/// the same modem packet would move its air past the transmit-complete stamp
/// the time sync path model starts from.
pub(crate) fn carries_time_sync(frame: &[u8], sdk_wire: &[u8]) -> bool {
    use sedsnet::config::DataType;
    super::sdk_wire_frames(frame, sdk_wire)
        .iter()
        .any(|record| {
            sedsnet::wire_format::peek_frame_info_unchecked(record).is_ok_and(|info| {
                matches!(
                    info.envelope.ty,
                    DataType::TimeSyncAnnounce
                        | DataType::TimeSyncRequest
                        | DataType::TimeSyncResponse
                )
            })
        })
}

/// FEC state for the radio link statistics route.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct FecStatus {
    /// The router sends repairs on the radio side (router-wide switch).
    pub enabled: bool,
    /// Repairs per block the encoder uses now (0: adaptive off on a clean
    /// link, apart from probes).
    pub active_repairs: u8,
    /// RF's frames lost before repair, as the station measured them (per
    /// mille); None until measured.
    pub loss_permille: Option<u16>,
    pub protected_frames: u32,
    /// Repairs the encoder emitted (written or skipped).
    pub repairs_emitted: u32,
    pub repairs_written: u64,
    pub repair_bytes_written: u64,
    /// Repairs that did not fit the station's window and were dropped.
    pub repairs_skipped: u64,
    pub repair_bytes_skipped: u64,
    /// RF's repairs received, frames rebuilt from them, and blocks with more
    /// losses than repairs.
    pub repairs_received: u32,
    pub recovered_frames: u32,
    pub unrecoverable_blocks: u32,
}
pub(crate) fn status() -> Option<FecStatus> {
    let radio = super::slot_grid::radio_side()?;
    let router = crate::telemetry_task::network_time_router()?;
    let stats = router.fec_side_stats(radio).ok()?;
    Some(FecStatus {
        enabled: router.fec_enabled(),
        active_repairs: stats.active_repairs,
        loss_permille: (stats.loss_permille != sedsnet::fec::FEC_LOSS_UNKNOWN)
            .then_some(stats.loss_permille),
        protected_frames: stats.protected_frames,
        repairs_emitted: stats.repair_frames_sent,
        repairs_written: COUNTERS.repairs_written.load(Ordering::Relaxed),
        repair_bytes_written: COUNTERS.repair_bytes_written.load(Ordering::Relaxed),
        repairs_skipped: COUNTERS.repairs_skipped.load(Ordering::Relaxed),
        repair_bytes_skipped: COUNTERS.repair_bytes_skipped.load(Ordering::Relaxed),
        repairs_received: stats.repair_frames_received,
        recovered_frames: stats.recovered_frames,
        unrecoverable_blocks: stats.unrecoverable_blocks,
    })
}
