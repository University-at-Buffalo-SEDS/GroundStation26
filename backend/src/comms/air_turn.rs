//! Heard-air bookkeeping, the mesh turn gate and the ABORT copy schedule.

use super::*;

// When the modem last output air from another station (the AV bay's turn):
// virtual ms in simulation, wall ms since AIR_RX_BASE otherwise; 0 = never.
// One direct radio link per station process.
pub(super) static AIR_RX_VIRTUAL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(super) static AIR_RX_WALL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(super) static AIR_RX_BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
pub(crate) fn note_air_rx_now() {
    AIR_BURSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_any(abort_state_now_ms());
    let base = *AIR_RX_BASE.get_or_init(Instant::now);
    let wall = Instant::now().saturating_duration_since(base).as_millis() as u64 + 1;
    AIR_RX_WALL_MS.store(wall, std::sync::atomic::Ordering::Release);
    AIR_RX_VIRTUAL_MS.store(
        crate::simulation_clock_ms().map_or(0, |ms| ms + 1),
        std::sync::atomic::Ordering::Release,
    );
}
// The heard air that last carried an AV-bay frame: the AIR_RX stamp when the
// frame decoded (port of second-gap-health 1ab9ce2 / 185b3b9). The turn gate
// and the ABORT gap copies (AirBursts) both use this stamp.
pub(super) static AIR_AV_BAY_WALL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(super) static AIR_AV_BAY_VIRTUAL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Classifies a heard frame. The station's writes travel in the RR envelope as
/// AV-bay data or commands (kinds 5, 6): station. Other RR kinds (relays to the
/// station, mesh control) are not classified. A plain SDK frame is classified
/// by its SEDSnet source address: the station ("GS"), the RRLS (neither), or an
/// AV-bay board. A plain frame whose header does not decode (compact reference,
/// fragment) is AV-bay air: only the AV bay writes plain frames on the air, and
/// in the cons-b fullnet 60% of RF's bursts carried only those.
pub(super) fn heard_frame_source(payload: &[u8]) -> Option<rfd_capacity::HeardSource> {
    if let Some(kind) = crate::rrls::kind_of(payload) {
        return matches!(kind, 5 | 6).then_some(rfd_capacity::HeardSource::Station);
    }
    let Ok(info) = serialize::peek_frame_info_unchecked(payload) else {
        return Some(rfd_capacity::HeardSource::AvBay);
    };
    let source = info.envelope.source_address;
    if source == sedsnet::packet::sender_address_u32("GS") {
        Some(rfd_capacity::HeardSource::Station)
    } else if source == sedsnet::packet::sender_address_u32("RRLS") {
        None
    } else {
        Some(rfd_capacity::HeardSource::AvBay)
    }
}
#[cfg(all(test, target_os = "linux"))]
pub(super) fn note_heard_frame(payload: &[u8]) {
    note_heard_frame_of(payload, true);
}
/// `note_heard_frame` for a frame received as a command (`command`) or a
/// data frame (link version 2 takes RF's beacon from command frames only).
pub(super) fn note_heard_frame_of(payload: &[u8], command: bool) {
    use std::sync::atomic::Ordering;
    let source = heard_frame_source(payload);
    if let Some(at) = last_air_rx() {
        let local = slot_grid::local_ms(at.0, at.1);
        // RF's beacon (a command frame) and the off-grid air check.
        slot_grid::note_heard_link(
            payload,
            source == Some(rfd_capacity::HeardSource::AvBay),
            local,
            command,
        );
        if source == Some(rfd_capacity::HeardSource::Station) {
            rrls_abort_repeat_note_heard(payload, local);
        }
        // An RRLS's own frame: the station keeps the RRLS's slot clear.
        if source.is_none() && !crate::rrls::is_rrls() {
            slot_grid::note_rrls_heard(local);
        }
    }
    if source != Some(rfd_capacity::HeardSource::AvBay) {
        return;
    }
    let (wall, virtual_ms) = (
        AIR_RX_WALL_MS.load(Ordering::Acquire),
        AIR_RX_VIRTUAL_MS.load(Ordering::Acquire),
    );
    if wall == 0 {
        return;
    }
    AIR_AV_BAY_WALL_MS.store(wall, Ordering::Release);
    AIR_AV_BAY_VIRTUAL_MS.store(virtual_ms, Ordering::Release);
    AIR_BURSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_av_bay();
}
pub(super) fn last_av_bay_air() -> Option<(Instant, Option<u64>)> {
    use std::sync::atomic::Ordering;
    let wall = AIR_AV_BAY_WALL_MS.load(Ordering::Acquire);
    let base = *AIR_RX_BASE.get()?;
    (wall != 0).then(|| {
        let virtual_ms = AIR_AV_BAY_VIRTUAL_MS.load(Ordering::Acquire);
        (
            base + Duration::from_millis(wall - 1),
            (virtual_ms != 0).then(|| virtual_ms - 1),
        )
    })
}
pub(super) fn last_air_rx() -> Option<(Instant, Option<u64>)> {
    let wall = AIR_RX_WALL_MS.load(std::sync::atomic::Ordering::Acquire);
    let base = *AIR_RX_BASE.get()?;
    (wall != 0).then(|| {
        let virtual_ms = AIR_RX_VIRTUAL_MS.load(std::sync::atomic::Ordering::Acquire);
        (
            base + Duration::from_millis(wall - 1),
            (virtual_ms != 0).then(|| virtual_ms - 1),
        )
    })
}
/// RR mesh control the station sends at priority 255: HEALTH, READY and the
/// budget/RF-profile control frames (BASE/REVOKE/ACK and paid budget frames).
/// The RR marker gives the mesh kind (rrls.rs HEALTH 0, READY 7, BUDGET_CONTROL 13,
/// RF_PROFILE_CONTROL 14). They take the station's turn gap after the AV
/// bay's air like ordinary frames, held at most MESH_CONTROL_TURN_HOLD_MS.
/// Sent out of turn, the 500 ms HEALTH met RF's burst on air: in the confirm6
/// fullnet 19 of the 34 RF bursts the station lost overlapped a 21-byte
/// HEALTH, two of them the Abort's reply with every AV-bay Abort status
/// (FC shown at 990 and 964 ms instead of about 210 ms).
pub(super) fn is_mesh_control_frame(bytes: &[u8]) -> bool {
    matches!(crate::rrls::kind_of(bytes), Some(0 | 7 | 13 | 14))
}
/// A station's own RR mesh frames other than mesh control: POSITION 8,
/// SETTINGS 10 (pairing included), HOST_CONTROL 11 (the RRLS's observe
/// refresh and discovery queries) and the primary's STATION_STATE 16. Relayed
/// DOWN/UP data and commands are not.
pub(super) fn is_station_own_mesh_frame(bytes: &[u8]) -> bool {
    matches!(crate::rrls::kind_of(bytes), Some(8 | 10 | 11 | 16))
}
/// Longest a write of RR mesh control alone waits for the station's turn gap
/// before it goes anyway. RF's turns open a gap every 200 ms, so this only
/// bounds a turn that never comes; the 2 s HEALTH leases (rrls.rs LEASE_MS,
/// budget_negotiation LEASE_MS) then see HEALTH at most 500 + 250 ms apart.
/// With RF silent past TURN_FREE_RUN_SILENCE_MS, or while relaying through
/// the RRLS, the gate is open and nothing is held.
/// Link version 1's value; version 2 scales it to its 250 ms turn
/// (`TurnPlan::mesh_control_turn_hold_ms`).
pub(crate) const MESH_CONTROL_TURN_HOLD_MS: u64 = 250;
/// Mesh control takes only a young gap: at most this long after the AV bay's
/// air was last heard. RF's next turn starts 200 ms after its last one began
/// and is heard only once its air packet arrives, so later in an unused gap
/// HEALTH met RF's next burst on air (confirm7b: 15 of 45 lost RF bursts).
pub(crate) const MESH_CONTROL_GAP_WINDOW_MS: u64 = 60;
/// A mesh write is never held for a turn when it carries an SDK ABORT
/// (wrapped as AV-bay or uplink data) and every other frame in it is RR mesh
/// control. A write of mesh control alone takes the turn gap unless
/// `control_may_bypass` (it has waited MESH_CONTROL_TURN_HOLD_MS).
/// A mesh write carries an ABORT: the station's own, a relayed one, or an
/// RRLS operator's manual Abort, which travels as a command-proxy request
/// in HOST_CONTROL (kind 11).
pub(super) fn mesh_write_carries_abort(first: &[u8], follower: Option<&[u8]>) -> bool {
    let abort = |bytes: &[u8]| match crate::rrls::kind_of(bytes) {
        Some(2 | 5) => crate::rrls::payload_unchecked(bytes).is_some_and(is_abort_frame),
        Some(11) => crate::rrls::payload_unchecked(bytes)
            .is_some_and(crate::command_proxy::is_abort_request_unchecked),
        _ => false,
    };
    abort(first) || follower.is_some_and(abort)
}
pub(super) fn mesh_write_bypasses_turn(
    first: &[u8],
    follower: Option<&[u8]>,
    control_may_bypass: bool,
) -> bool {
    let abort = |bytes: &[u8]| {
        matches!(crate::rrls::kind_of(bytes), Some(2 | 5))
            && crate::rrls::payload_unchecked(bytes).is_some_and(is_abort_frame)
    };
    let bypass = |bytes: &[u8]| is_mesh_control_frame(bytes) || abort(bytes);
    bypass(first)
        && follower.is_none_or(bypass)
        && (control_may_bypass || abort(first) || follower.is_some_and(abort))
}
impl UartWriteState {
    /// Whether a write of mesh control alone may now skip the turn gap: it has
    /// waited MESH_CONTROL_TURN_HOLD_MS. Starts the wait on first asking.
    pub(super) fn mesh_control_may_bypass(
        &mut self,
        first: &[u8],
        follower: Option<&[u8]>,
        wall: Instant,
        clock: Option<u64>,
    ) -> bool {
        if !(is_mesh_control_frame(first) && follower.is_none_or(is_mesh_control_frame)) {
            return false;
        }
        let since = *self.mesh_control_held.get_or_insert((wall, clock));
        let waited = match (since.1, clock) {
            (Some(then), Some(now)) => now.saturating_sub(then),
            _ => wall.saturating_duration_since(since.0).as_millis() as u64,
        };
        waited >= slot_grid::turn_plan().mesh_control_turn_hold_ms
    }
}
/// An SDK FLIGHT_STATE frame carrying Aborted (15): the Abort's flight-state
/// write. RF latches the Abort from it, so like ABORT it is never held for an
/// air turn.
pub(crate) fn is_abort_flight_state(payload: &[u8]) -> bool {
    serialize::peek_frame_info_unchecked(payload)
        .is_ok_and(|info| info.envelope.ty == crate::telemetry_schema::data_type("FLIGHT_STATE"))
        && serialize::unpack_packet(payload).is_ok_and(|packet| packet.payload() == [15])
}
/// Extra copies of an Abort's FLIGHT_STATE=15 write, ahead of the reliable
/// resend schedule (400 ms): under loss each lost copy otherwise cost RF a
/// whole retry interval (range fullnet: RF first heard it 1.7 s after the
/// press). The write itself bypasses the air turn, as ABORT does; the copies,
/// due 110 and 220 ms after it, take the station's next gap after RF's air.
/// Sent blind they would land inside RF's burst about half the time (RF holds
/// the air for up to about 108 ms of each 200 ms turn), where RF cannot hear
/// them and the station cannot hear RF; in the gap the first copy reaches RF
/// within 110 + 138 ms whatever the write's phase. They stop once RF, FC and
/// PB all show the Abort; there is no further repetition.
/// Link version 1's offsets; version 2 scales them to its 250 ms turn
/// (`TurnPlan::abort_state_copy_offsets_ms`).
pub(crate) const ABORT_STATE_COPY_OFFSETS_MS: [u64; 2] = [110, 220];
#[derive(Default)]
pub(crate) struct AbortStateBurst {
    pub(super) copies: Vec<(u64, Vec<u8>)>,
    pub(super) last: Option<u64>,
    /// The last FLIGHT_STATE=15 frame written (packet ID, bytes): what an
    /// ABORT gap copy carries while the station's own write is owed.
    pub(super) frame: Option<(u64, Vec<u8>)>,
}
impl AbortStateBurst {
    /// A FLIGHT_STATE=15 write went out: schedule its copies (once per packet).
    pub(crate) fn note_written(&mut self, now_ms: u64, payload: &[u8]) -> bool {
        if !is_abort_flight_state(payload) {
            return false;
        }
        let Ok(packet) = serialize::unpack_packet(payload) else {
            return false;
        };
        let id = packet.packet_id();
        self.frame = Some((id, payload.to_vec()));
        if self.last == Some(id) {
            return false;
        }
        self.last = Some(id);
        self.copies = slot_grid::turn_plan()
            .abort_state_copy_offsets_ms
            .iter()
            .map(|at| (now_ms + at, payload.to_vec()))
            .collect();
        AV_BAY_ABORT_SHOWN.store(0, std::sync::atomic::Ordering::Release);
        true
    }
    /// The next copy that is due, unless the AV bay already shows the Abort.
    pub(crate) fn take_due(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if AV_BAY_ABORT_SHOWN.load(std::sync::atomic::Ordering::Acquire) & 0b111 == 0b111 {
            self.copies.clear();
            return None;
        }
        let index = self.copies.iter().position(|(at, _)| *at <= now_ms)?;
        Some(self.copies.remove(index).1)
    }
}
pub(super) static ABORT_STATE_BURST: std::sync::Mutex<Option<AbortStateBurst>> =
    std::sync::Mutex::new(None);
/// The station's own Aborted FLIGHT_STATE write (its packet ID, from
/// own_network_variable) while it is owed: pending in the SDK, or an AV-bay
/// board does not read Aborted yet. Every ABORT gap copy carries it in the
/// same write (R2-range: RF and PB, which take an Abort only from
/// FLIGHT_STATE, waited 3.3 s for it while ABORT copies kept going).
pub(super) static ABORT_GAP_FLIGHT_STATE: std::sync::Mutex<Option<u64>> =
    std::sync::Mutex::new(None);
/// Set by the operator Abort re-send while the station's Aborted FLIGHT_STATE
/// is owed; None when every AV-bay board reads Aborted, or on Reset.
pub(crate) fn set_abort_gap_flight_state(own_write: Option<u64>) {
    *ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = own_write;
}
#[cfg(test)]
pub(crate) fn abort_gap_flight_state_for_test() -> Option<u64> {
    *ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// The FLIGHT_STATE=15 frame an ABORT gap copy carries now, if any: the last
/// one written, only when it is the station's owed own write. Only the bytes
/// the SDK wrote, with their reliable header: a copy built from the station's
/// own value (no reliable header) reached RF first, RF applied it and then
/// dropped the SDK's own write as a repeat, and relayed nothing to PB and FC
/// on CAN until a later write 3-4 s on (CAN trace, Abort mid-stream at 30 %).
pub(super) fn abort_gap_flight_state_frame() -> Option<Vec<u8>> {
    let owed = (*ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner))?;
    ABORT_STATE_BURST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|burst| burst.frame.as_ref())
        .filter(|(id, _)| *id == owed)
        .map(|(_, bytes)| bytes.clone())
}
/// Set while the radio writer sends one of those copies (one station radio
/// writer per process).
pub(super) static SENDING_ABORT_STATE_COPY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// RF, FC and PB (board_abort BOARDS 0..2) that show the Abort since the last
/// FLIGHT_STATE=15 write.
pub(super) static AV_BAY_ABORT_SHOWN: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);
pub(crate) fn note_board_abort_shown(index: usize) {
    if index < 8 {
        AV_BAY_ABORT_SHOWN.fetch_or(1 << index, std::sync::atomic::Ordering::AcqRel);
    }
}
pub(super) fn abort_state_now_ms() -> u64 {
    crate::simulation_clock_ms().unwrap_or_else(unix_now_ms)
}
/// How one write of an Abort-critical frame (ABORT, the Abort's
/// FLIGHT_STATE=15) is admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AbortWrite {
    /// Bypass the air turn.
    Now,
    /// Take the station's gap: the turn gate is open for it now.
    InGap,
    /// Refuse for now (the writer retries on its next pass).
    Hold,
}
/// After an operator Abort, the station's AV-bay readback queries
/// (board_recovery/abort_confirm.rs poll_av_bay) are Abort-critical: a
/// BOARD_RECOVERY_REQUEST then takes the turn gap with the critical airtime
/// loan instead of the command lane's control-capacity hold. In the T30
/// fullnet that hold kept them back while the AV-bay boards' own Abort status
/// pushes had all been lost, and FC was shown Aborted 11.7 s late. They still
/// wait for the gap, and the ABORT gap copies go first (service_transmit).
pub(super) static ABORT_READBACK_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(crate) fn set_abort_readback_active(active: bool) {
    ABORT_READBACK_ACTIVE.store(active, std::sync::atomic::Ordering::Release);
}
pub(crate) fn abort_readback_active() -> bool {
    ABORT_READBACK_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
}
/// An SDK BOARD_RECOVERY_REQUEST while the Abort readback runs.
pub(super) fn abort_readback_query(sdk_payload: &[u8]) -> bool {
    abort_readback_active()
        && serialize::peek_frame_info_unchecked(sdk_payload).is_ok_and(|info| {
            info.envelope.ty == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
        })
}
/// When the station last heard any air, and air that carried an AV-bay frame
/// (station clock ms; the latter is the same stamp the turn gate uses).
#[derive(Default)]
pub(crate) struct AirBursts {
    pub(super) last_any: Option<u64>,
    pub(super) last_av: Option<u64>,
}
impl AirBursts {
    pub(crate) fn note_any(&mut self, now_ms: u64) {
        self.last_any = Some(now_ms);
    }
    /// The frame just decoded was the AV bay's: it ended with the last heard air.
    pub(crate) fn note_av_bay(&mut self) {
        self.last_av = self.last_any;
    }
    /// The station's young gap after an AV-bay burst it heard: quiet air for the
    /// gate's quiet time (`quiet_ms`, 3 x S6 = 30 ms on the shipped profile; any
    /// heard air counts), and the AV bay's air heard at most
    /// MESH_CONTROL_GAP_WINDOW_MS ago.
    pub(crate) fn young_heard_gap(&self, now_ms: u64, quiet_ms: u64) -> bool {
        let (Some(any), Some(av)) = (self.last_any, self.last_av) else {
            return false;
        };
        now_ms.saturating_sub(any) >= quiet_ms
            && now_ms.saturating_sub(av) <= MESH_CONTROL_GAP_WINDOW_MS
    }
}
pub(super) static AIR_BURSTS: std::sync::Mutex<AirBursts> = std::sync::Mutex::new(AirBursts {
    last_any: None,
    last_av: None,
});
/// An Abort's ABORT goes again in every young gap after an RF burst the
/// station heard, until every ABORT owner has acknowledged it or this window
/// ends (the SDK's own 4.8 s reliable window). FC latches only on ABORT; with
/// copies only on the SDK's 400 ms timer, each waiting for a heard gap, the
/// 30% loss R30 fullnet sent them 0.5-1.1 s apart and FC showed the Abort at
/// 2709 ms after four copies were lost. Gaps are never predicted: RF opens a
/// turn when traffic arrives, so a predicted gap met RF's air in 13-15% of
/// windows on the range traces.
pub(crate) const ABORT_GAP_COPY_WINDOW_MS: u64 = 4_800;
/// One copy per heard gap (RF's turns are 200 ms apart).
pub(crate) const ABORT_GAP_COPY_MIN_SPACING_MS: u64 = 150;
#[derive(Default)]
pub(crate) struct AbortGapCopies {
    pub(super) current: Option<(u64, Vec<u8>, u64)>,
    pub(super) last_copy: Option<u64>,
}
impl AbortGapCopies {
    /// The first write of an ABORT packet: copies of it follow.
    pub(crate) fn note_written(&mut self, id: u64, payload: &[u8], now_ms: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|(held, _, _)| *held == id)
        {
            return;
        }
        self.current = Some((id, payload.to_vec(), now_ms));
        self.last_copy = Some(now_ms);
    }
    /// The copy to write now, if one is due: in a young heard gap (or the
    /// station's safety slot) not yet used by a copy.
    pub(crate) fn take_due(&mut self, now_ms: u64, heard_gap: bool) -> Option<Vec<u8>> {
        self.take_due_sticky(now_ms, heard_gap, abort_sticky_owed())
    }
    /// `sticky`: an operator Abort is not yet confirmed (abort_sticky_owed):
    /// the copies go on past ABORT_GAP_COPY_WINDOW_MS, with no cap, until it
    /// is. Every other ABORT (automatic aborts) keeps the window.
    pub(crate) fn take_due_sticky(
        &mut self,
        now_ms: u64,
        heard_gap: bool,
        sticky: bool,
    ) -> Option<Vec<u8>> {
        let (_, bytes, first) = self.current.as_ref()?;
        if !sticky && now_ms.saturating_sub(*first) >= ABORT_GAP_COPY_WINDOW_MS {
            self.current = None;
            return None;
        }
        if !heard_gap
            || self
                .last_copy
                .is_some_and(|last| now_ms.saturating_sub(last) < ABORT_GAP_COPY_MIN_SPACING_MS)
        {
            return None;
        }
        self.last_copy = Some(now_ms);
        Some(bytes.clone())
    }
    /// On the locked grid: the copy to write now, if one is due. One goes in
    /// every turn's station window (`slot_open`: the window takes an Abort
    /// now and no Abort-critical write went in it yet this turn).
    pub(crate) fn take_due_slot(
        &mut self,
        now_ms: u64,
        slot_open: bool,
        sticky: bool,
    ) -> Option<Vec<u8>> {
        let (_, bytes, first) = self.current.as_ref()?;
        if !sticky && now_ms.saturating_sub(*first) >= ABORT_GAP_COPY_WINDOW_MS {
            self.current = None;
            return None;
        }
        if !slot_open {
            return None;
        }
        self.last_copy = Some(now_ms);
        Some(bytes.clone())
    }
    /// The SDK no longer holds the packet: every owner acknowledged it. A
    /// sticky operator Abort is not retired by acknowledgements: only the
    /// rocket's Aborted state (or the operator) ends it (abort_sticky_owed).
    pub(crate) fn retire_unless(&mut self, still_pending: impl Fn(u64) -> bool) {
        self.retire_unless_sticky(still_pending, abort_sticky_owed());
    }
    pub(crate) fn retire_unless_sticky(
        &mut self,
        still_pending: impl Fn(u64) -> bool,
        sticky: bool,
    ) {
        if !sticky
            && self
                .current
                .as_ref()
                .is_some_and(|(id, _, _)| !still_pending(*id))
        {
            self.current = None;
        }
    }
    /// The SDK's own re-send of `id` waits while a copy left in this turn.
    pub(super) fn copied_recently(&self, id: u64, now_ms: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(held, _, _)| *held == id)
            && self
                .last_copy
                .is_some_and(|last| now_ms.saturating_sub(last) < ABORT_GAP_COPY_MIN_SPACING_MS)
    }
    pub(super) fn active(&self) -> Option<u64> {
        self.current.as_ref().map(|(id, _, _)| *id)
    }
}
/// An operator Abort the rocket has not confirmed: set by the operator
/// Abort re-send (manual_abort_resend.rs) while it is armed and an AV-bay
/// board (RF, FC, PB) does not yet read Aborted from what the rocket reports
/// over the radio; cleared once every one does, or by the operator (Reset:
/// the station leaves Aborted), or when a recovery takes over. While set the
/// ABORT copies go in every safety slot (or heard gap) with no time cap.
static ABORT_STICKY_OWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn set_abort_sticky_owed(owed: bool) {
    ABORT_STICKY_OWED.store(owed, std::sync::atomic::Ordering::Release);
}
pub(crate) fn abort_sticky_owed() -> bool {
    ABORT_STICKY_OWED.load(std::sync::atomic::Ordering::Acquire)
}
/// The station owes the AV bay an Abort on the radio: an operator Abort not
/// yet confirmed, or an Abort whose copies still run (an automatic Abort
/// within ABORT_GAP_COPY_WINDOW_MS).
pub(crate) fn abort_owed() -> bool {
    abort_sticky_owed()
        || ABORT_GAP_COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|copies| copies.current.as_ref())
            .is_some_and(|(_, _, first)| {
                abort_state_now_ms().saturating_sub(*first) < ABORT_GAP_COPY_WINDOW_MS
            })
}
pub(super) static ABORT_GAP_COPIES: std::sync::Mutex<Option<AbortGapCopies>> =
    std::sync::Mutex::new(None);
/// PILOT is open (crate::abort_after_pilot): drop every queued ABORT copy of
/// this writer: the ABORT gap copies (sticky ones too), the early Aborted
/// FLIGHT_STATE copies, the owed FLIGHT_STATE that rides the gap copies and
/// a standby RRLS's repeat. While PILOT stays due none is scheduled again.
pub(crate) fn drop_abort_repeats() {
    set_abort_sticky_owed(false);
    set_abort_gap_flight_state(None);
    if let Some(copies) = ABORT_GAP_COPIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        copies.current = None;
    }
    if let Some(burst) = ABORT_STATE_BURST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        burst.copies.clear();
    }
    RRLS_ABORT_REPEAT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .current = None;
}
#[cfg(test)]
pub(crate) fn sending_abort_gap_copy_for_test() -> bool {
    SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire)
}
/// Set while the radio writer sends an ABORT gap copy.
pub(super) static SENDING_ABORT_GAP_COPY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// The station router's view: drop the copies once the ABORT is no longer
/// pending (all owners acknowledged, or the SDK gave up). Cheap when idle.
pub(crate) fn retire_abort_gap_copies(router: &sedsnet::router::Router) {
    let mut guard = ABORT_GAP_COPIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(copies) = guard.as_mut() else { return };
    let Some(id) = copies.active() else { return };
    let pending = router
        .export_reliable_pending_stats()
        .iter()
        .any(|row| row.packet_id == id);
    copies.retire_unless(|_| pending);
}
/// A re-send taking the station's gap starts a random 0..=this many ms into
/// it, so successive re-sends never sit at one phase of RF's turn. The gap
/// is about 62 ms and the write must end before RF's next burst.
pub(crate) const ABORT_RESEND_GAP_JITTER_MS: u64 = 20;
/// With no turns (RF silent or gone, or relaying), a re-send leaves on the
/// SDK's 400 ms timer plus a random 0..=this many ms.
pub(crate) const ABORT_RESEND_FREE_JITTER_MS: u64 = 40;
/// The first write of an Abort-critical packet goes at once, out of turn: it
/// is never held. Its re-sends (the SDK's 400 ms retries, the same packet)
/// went out of turn too, so a press that landed in RF's burst put every copy
/// in RF's burst (400 ms is two turns): range4 lost all 6 copies of one
/// Abort, and the FC status those copies hit 4 times. A re-send now takes
/// the station's gap after RF's air, at a random offset into it; with no
/// turns it leaves after a small random delay instead, so it never waits on
/// a turn that does not exist.
#[derive(Default)]
pub(crate) struct AbortCopies {
    pub(super) written: VecDeque<u64>,
    /// The re-send now waiting and when it may leave.
    pub(super) hold: Option<(u64, u64)>,
}
impl AbortCopies {
    /// `turns`: the station is taking turns with RF now. `gap_open`: the turn
    /// gate would admit an ordinary write now. `draw(n)`: random in 0..n.
    pub(crate) fn decide(
        &mut self,
        id: u64,
        now_ms: u64,
        turns: bool,
        gap_open: bool,
        draw: impl FnOnce(u64) -> u64,
    ) -> AbortWrite {
        if !self.written.contains(&id) {
            return AbortWrite::Now;
        }
        if turns && !gap_open {
            // Jitter afresh in the next gap.
            self.hold = None;
            return AbortWrite::Hold;
        }
        let limit = if turns {
            ABORT_RESEND_GAP_JITTER_MS
        } else {
            ABORT_RESEND_FREE_JITTER_MS
        };
        let until = match self.hold {
            Some((held, at)) if held == id => at,
            _ => {
                let at = now_ms + draw(limit + 1).min(limit);
                self.hold = Some((id, at));
                at
            }
        };
        if now_ms < until {
            AbortWrite::Hold
        } else if turns {
            AbortWrite::InGap
        } else {
            AbortWrite::Now
        }
    }
    pub(crate) fn note_written(&mut self, id: u64) {
        if !self.written.contains(&id) {
            self.written.push_back(id);
            if self.written.len() > 32 {
                self.written.pop_front();
            }
        }
        if self.hold.is_some_and(|(held, _)| held == id) {
            self.hold = None;
        }
    }
}
pub(super) static ABORT_COPIES: std::sync::Mutex<Option<AbortCopies>> = std::sync::Mutex::new(None);
/// Random in 0..n for the re-send jitter.
pub(super) fn abort_jitter_draw(n: u64) -> u64 {
    static STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut x = STATE.load(std::sync::atomic::Ordering::Relaxed);
    if x == 0 {
        x = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0x9e37_79b9, |d| d.as_nanos() as u64)
            | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, std::sync::atomic::Ordering::Relaxed);
    x % n.max(1)
}
/// The SDK packet an Abort-critical write carries (ABORT, or the Abort's
/// FLIGHT_STATE=15 other than a scheduled early copy), if this is one.
pub(super) fn abort_critical_id(payload: &[u8]) -> Option<u64> {
    if SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let critical = is_abort_frame(payload)
        || (is_abort_flight_state(payload)
            && !SENDING_ABORT_STATE_COPY.load(std::sync::atomic::Ordering::Acquire));
    critical
        .then(|| {
            serialize::unpack_packet(payload)
                .ok()
                .map(|packet| packet.packet_id())
        })
        .flatten()
}
impl UartWriteState {
    /// A new Abort on this link: an Abort-critical write whose packet this
    /// link has not yet written. It is never held by a pacing model (the
    /// modem packet gap, the air-share debt or the control loans of earlier
    /// writes, all on clocks a host stall inflates); only bytes still on the
    /// wire (and CTS) make it wait. Its own air is still charged, so the
    /// frames after it pay for it. Re-sends on this link keep their pacing
    /// and AbortCopies policy.
    pub(super) fn new_abort_write(&self, payload: &[u8]) -> bool {
        abort_critical_id(payload).is_some_and(|id| !self.abort_written.contains(&id))
    }
    /// On the locked grid, an SDK re-send of an ABORT this link already wrote
    /// in this turn's window (its first write, a gap copy or a re-send: the
    /// same packet ID) is complete without a second write: the window carries
    /// one Abort, and a held re-send would stall the station's uplink.
    pub(super) fn abort_resend_absorbed(&self, payload: &[u8]) -> bool {
        if SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire)
            || !is_abort_frame(payload)
            || self.new_abort_write(payload)
        {
            return false;
        }
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        self.radio_capacity
            .as_ref()
            .is_some_and(|cap| cap.turn_slots_locked(wall, clock))
            && slot_grid::grid_now(slot_grid::local_ms(wall, clock))
                .is_some_and(|(turn, _)| slot_grid::abort_written_in(turn))
    }
    pub(super) fn note_abort_critical_written(&mut self, payload: &[u8]) {
        let Some(id) = abort_critical_id(payload) else {
            return;
        };
        if !self.abort_written.contains(&id) {
            self.abort_written.push_back(id);
            if self.abort_written.len() > 32 {
                self.abort_written.pop_front();
            }
        }
    }
}
impl UartComms {
    /// A standby RRLS: its repeat of the station's operator Abort, in its
    /// safety slot (slot 1) of the locked grid, once per turn while due
    /// (RrlsAbortRepeat).
    pub(super) fn service_rrls_abort_repeat(&mut self) {
        // PILOT is open: the RRLS repeats no ABORT.
        if crate::abort_after_pilot::ended() {
            return;
        }
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        let local = slot_grid::local_ms(wall, clock);
        let Some((turn, _)) = slot_grid::grid_now(local) else {
            return;
        };
        // Link version 2 admits the repeat by its actual size: the held
        // ABORT in its self-checked RR envelope and UART frame.
        let repeat_bytes = RRLS_ABORT_REPEAT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .held_len()
            .map(|sdk| {
                sdk + crate::rrls::RR_SELF_CHECKED_OVERHEAD
                    + self.raw_uart_frame_wait.framing.header_bytes()
            });
        let open = {
            let mut state = self.write_lock.lock().unwrap();
            state.sync_turn(false, true);
            state.relay_link
                && state.radio_capacity.as_ref().is_some_and(|cap| {
                    cap.turn_slots_locked(wall, clock)
                        && cap.safety_slot_open_for(repeat_bytes, wall, clock)
                })
        };
        if !open {
            return;
        }
        let shown = AV_BAY_ABORT_SHOWN.load(std::sync::atomic::Ordering::Acquire) & 0b111 == 0b111;
        let Some(abort) = RRLS_ABORT_REPEAT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_due(local, turn, shown)
        else {
            return;
        };
        SENDING_RRLS_ABORT_REPEAT.store(true, std::sync::atomic::Ordering::Release);
        let refused = self.send_data_with_priority(&abort, 255).is_err();
        SENDING_RRLS_ABORT_REPEAT.store(false, std::sync::atomic::Ordering::Release);
        if refused {
            // UART busy: the slot's start window may still take it.
            RRLS_ABORT_REPEAT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last_turn = None;
        }
    }
    /// No ABORT gap copies on an RRLS link or while the primary relays.
    pub(super) fn relay_link_state(&self, state: &UartWriteState) -> bool {
        state.relay_link || crate::rrls::primary_relaying()
    }
}
impl UartWriteState {
    /// Brings the turn gate up to date for `payload` and decides whether it
    /// bypasses the turn: Some(bypass), or None while an Abort-critical
    /// re-send is held (AbortCopies). `write_bytes`: the UART-framed size of
    /// the write it leads (with its follower), when known: on the locked
    /// grid link version 2 admits an Abort-critical write by that size.
    pub(super) fn sync_turn_for(
        &mut self,
        payload: &[u8],
        write_bytes: Option<usize>,
    ) -> Option<bool> {
        self.sync_turn(false, true);
        if SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire) {
            // Sent only in a young heard gap: never held for a turn.
            self.sync_turn(true, true);
            return Some(true);
        }
        let Some(id) = abort_critical_id(payload) else {
            return Some(false);
        };
        // On the locked turn grid an Abort-critical write (the first write of
        // an Abort included) goes in this link's safety slot, never out of
        // turn: slot 0 of the station, slot 1 of a standby RRLS. It waits at
        // most one turn (200 ms) and is held by nothing else there: no pacing
        // model, no jitter, no copy spacing (the caller retries every pass).
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        if let Some(cap) = self
            .radio_capacity
            .as_ref()
            .filter(|cap| cap.turn_slots_locked(wall, clock))
        {
            // A re-send of an ABORT already copied this turn is absorbed
            // before this (abort_resend_absorbed).
            let _ = id;
            let open = match write_bytes {
                Some(bytes) => cap.safety_slot_open_for(Some(bytes), wall, clock),
                None => cap.safety_slot_open(wall, clock),
            };
            return if open {
                self.sync_turn(true, true);
                Some(true)
            } else {
                None
            };
        }
        // This link's first write of the packet: with the slot rules on and
        // the station taking turns with RF (the grid not locked yet), it takes
        // the station's next heard gap, never RF's air (an out-of-turn write
        // met RF's burst more often than not); with them off, or no turns, it
        // goes at once. AbortCopies and the gap copies are process-wide:
        // another link that already carried the same Abort must not turn
        // this link's first copy into a re-send.
        if self.new_abort_write(payload) {
            let (turns, gap_open) = self
                .radio_capacity
                .as_ref()
                .filter(|cap| cap.turn_gated())
                .map_or((false, true), |cap| {
                    (
                        cap.turn_taking_now(wall, clock),
                        cap.turn_gap_open(wall, clock),
                    )
                });
            if first_abort_waits_for_gap(slot_grid::slots_enabled(), turns, gap_open) {
                return None;
            }
            self.sync_turn(true, true);
            return Some(true);
        }
        if ABORT_GAP_COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|copies| copies.copied_recently(id, abort_state_now_ms()))
        {
            return None;
        }
        let (turns, gap_open) = self
            .radio_capacity
            .as_ref()
            .filter(|cap| cap.turn_gated())
            .map_or((false, true), |cap| {
                (
                    cap.turn_taking_now(wall, clock),
                    cap.turn_gap_open(wall, clock),
                )
            });
        let decision = ABORT_COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Default::default)
            .decide(id, abort_state_now_ms(), turns, gap_open, abort_jitter_draw);
        match decision {
            AbortWrite::Now => {
                self.sync_turn(true, true);
                Some(true)
            }
            AbortWrite::InGap => Some(false),
            AbortWrite::Hold => None,
        }
    }
}

/// The first write of an Abort waits (for the station's heard gap after RF's
/// air) only with the slot rules on, while the station takes turns with RF
/// and the gap is not open now. With the rules off, or no turns (RF silent,
/// relaying), it goes at once.
pub(crate) fn first_abort_waits_for_gap(slots_enabled: bool, turns: bool, gap_open: bool) -> bool {
    slots_enabled && turns && !gap_open
}

/// A standby RRLS repeats the station's operator Abort in its own slot
/// (slot 1) every turn while it keeps hearing the station's copies of it
/// (at least one within RRLS_ABORT_REPEAT_HOLD_MS) and the AV bay does not
/// yet show it. The station repeats until the rocket confirms Aborted; once
/// it stops (confirmed, or the operator's Reset) the RRLS stops within the
/// hold. Only on the locked grid (the slot exists).
pub(crate) const RRLS_ABORT_REPEAT_HOLD_MS: u64 = 1_000;
#[derive(Default, Debug)]
pub(crate) struct RrlsAbortRepeat {
    /// The station's ABORT (SDK frame as heard), its packet ID, and when a
    /// copy of it was last heard (slot_grid local ms).
    pub(crate) current: Option<(u64, Vec<u8>, u64)>,
    /// The grid turn the last repeat went in.
    pub(crate) last_turn: Option<u64>,
}
impl RrlsAbortRepeat {
    pub(crate) fn note_heard(&mut self, id: u64, sdk: &[u8], local: u64) {
        match self.current.as_mut() {
            Some((held, _, heard)) if *held == id => *heard = local,
            _ => {
                self.current = Some((id, sdk.to_vec(), local));
                self.last_turn = None;
                // What the AV bay showed belongs to an earlier Abort.
                AV_BAY_ABORT_SHOWN.store(0, std::sync::atomic::Ordering::Release);
            }
        }
    }
    /// The held ABORT's SEDSnet bytes, if one is held.
    pub(crate) fn held_len(&self) -> Option<usize> {
        self.current.as_ref().map(|(_, bytes, _)| bytes.len())
    }
    /// The repeat due in `turn` at `local`, if any (`av_bay_shown`: RF, FC and
    /// PB all show the Abort here).
    pub(crate) fn take_due(
        &mut self,
        local: u64,
        turn: u64,
        av_bay_shown: bool,
    ) -> Option<Vec<u8>> {
        let (_, bytes, heard) = self.current.as_ref()?;
        if av_bay_shown || local.saturating_sub(*heard) > RRLS_ABORT_REPEAT_HOLD_MS {
            self.current = None;
            return None;
        }
        if self.last_turn == Some(turn) {
            return None;
        }
        self.last_turn = Some(turn);
        Some(bytes.clone())
    }
}
pub(super) static RRLS_ABORT_REPEAT: std::sync::Mutex<RrlsAbortRepeat> =
    std::sync::Mutex::new(RrlsAbortRepeat {
        current: None,
        last_turn: None,
    });
/// Set while an RRLS writes its repeat of the station's ABORT: the mesh
/// admits that one SDK ABORT (rrls local_tx) and the turn gate treats it as
/// the RRLS's safety-slot write.
pub(crate) static SENDING_RRLS_ABORT_REPEAT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// An RRLS heard a station frame: remember an operator ABORT in it.
fn rrls_abort_repeat_note_heard(payload: &[u8], local: u64) {
    if !crate::rrls::is_rrls()
        || crate::abort_after_pilot::ended()
        || !matches!(crate::rrls::kind_of(payload), Some(5))
    {
        return;
    }
    let Some(sdk) = crate::rrls::payload_unchecked(payload).filter(|sdk| is_abort_frame(sdk))
    else {
        return;
    };
    let Ok(packet) = serialize::unpack_packet(sdk) else {
        return;
    };
    RRLS_ABORT_REPEAT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_heard(packet.packet_id(), sdk, local);
}
