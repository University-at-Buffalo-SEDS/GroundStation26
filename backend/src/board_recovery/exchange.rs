//! Candidate coordinator RPC primitive. It is not an authorization token.
//! The coordinator must independently retain host/proxy/Stop/journal fences.
use super::*;

const HARDENED: u8 = 0x20;
const SUPPORTED: u8 = 4;
const ABORT: u8 = 1;
const SAFE: u8 = 2;
/// Application polls per request. With the coordinator's poll interval this
/// covers the whole QUERY_TTL request lifetime.
pub(super) const POLL_BUDGET: usize = 32;

/// One immutable source-time boundary captured at CONFIRM admission. QUERY
/// may occur later; neither per-board preparation nor polls may restamp this.
#[derive(Clone, Copy)]
pub(super) struct ConfirmBoundary {
    utc: u64,
    /// Time-base epoch of `utc`: requests carry it, boundaries order by it.
    epoch: u16,
    captured: Stamp,
    clock_failure: crate::final_proof_clock::FailureFence,
}
impl ConfirmBoundary {
    pub(super) fn capture(router: &sedsnet::router::Router) -> Result<Self, &'static str> {
        let clock_failure = crate::final_proof_clock::FailureFence::capture();
        let stamp = crate::system_clock::required_control_network_stamp(router)
            .map_err(|_| "Network UTC unavailable")?;
        Ok(Self {
            clock_failure,
            utc: stamp.ms as u64,
            epoch: stamp.epoch,
            captured: Stamp::now(),
        })
    }
    pub(super) fn utc(self) -> u64 {
        self.utc
    }
    /// The boundary as a network stamp (epoch, timestamp).
    pub(super) fn stamp(self) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(self.epoch, self.utc as i64)
    }
    pub(super) fn clock_failure(self) -> crate::final_proof_clock::FailureFence {
        self.clock_failure
    }
    pub(super) fn monotonic_current(self, now: Stamp) -> bool {
        self.clock_failure.current().is_ok()
            && now
                .checked_duration_since(self.captured)
                .is_some_and(|age| age <= QUERY_TTL)
    }
    pub(super) fn current(self, router: &sedsnet::router::Router, now: Stamp) -> bool {
        // Its age on the network clock, across any step; never in the future.
        self.monotonic_current(now)
            && crate::network_stamp::is_fresh_on(
                router,
                self.stamp(),
                QUERY_TTL.as_millis() as u64,
                0,
            )
            && self.clock_failure.current().is_ok()
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Pending,
    Applied,
    Rejected(u8),
}

/// A new SDK envelope whose packet ID is not `taken`. The ID hashes a 16-bit
/// per-packet nonce, so a poll can draw the ID of the original or of an
/// earlier poll (pair-reset: PB failed "envelope identity repeated" once).
/// A repeat is drawn again, a bounded number of times.
fn fresh_envelope(
    mut make: impl FnMut() -> Result<Packet, &'static str>,
    taken: impl Fn(u64) -> bool,
) -> Result<Packet, &'static str> {
    for _ in 0..8 {
        let packet = make()?;
        if !taken(packet.packet_id()) {
            return Ok(packet);
        }
    }
    Err("Recovery SDK envelope identity repeated")
}

pub(super) struct Exchange {
    board: Board,
    router: Arc<sedsnet::router::Router>,
    pub(super) nonce: u64,
    issuer: u64,
    boot: u64,
    epoch: u32,
    desired: u8,
    started: Stamp,
    boundary: ConfirmBoundary,
    packet: Packet,
    poll_ids: Vec<u64>,
    terminal: Option<Outcome>,
}

impl Exchange {
    /// A fresh application QUERY, not discovery or SDK ACK, supplies the
    /// expected board identity. IO is inspectable for explicit commissioning;
    /// it never supplies an Applied result here.
    #[cfg(test)]
    fn prepare(
        board: Board,
        query: &Observation,
        nonce: u64,
        desired: u8,
        now: Stamp,
        router: Arc<sedsnet::router::Router>,
    ) -> Result<Self, &'static str> {
        // Legacy primitive controls supply a deterministic monotonic snapshot.
        // Production routes instead use capture() at actual CONFIRM admission.
        let stamp = crate::system_clock::required_control_network_stamp(&router)
            .map_err(|_| "Network UTC unavailable")?;
        let boundary = ConfirmBoundary {
            clock_failure: crate::final_proof_clock::FailureFence::capture(),
            utc: stamp.ms as u64,
            epoch: stamp.epoch,
            captured: now,
        };
        Self::prepare_at(board, query, nonce, desired, now, router, boundary)
    }
    #[cfg(test)]
    pub(super) fn prepare_at(
        board: Board,
        query: &Observation,
        nonce: u64,
        desired: u8,
        now: Stamp,
        router: Arc<sedsnet::router::Router>,
        boundary: ConfirmBoundary,
    ) -> Result<Self, &'static str> {
        Self::prepare_bound(
            board, query, nonce, OP_RECOVER, desired, now, router, boundary, None,
        )
    }
    /// RECOVER, or RESYNC to a frozen station phase. RESYNC never carries a
    /// commissioning or FIRST binding; its completion proof is the same.
    #[expect(
        clippy::too_many_arguments,
        reason = "Independent owner query and original boundary remain explicit"
    )]
    pub(super) fn prepare_operation_at(
        board: Board,
        query: &Observation,
        nonce: u64,
        operation: u8,
        desired: u8,
        now: Stamp,
        router: Arc<sedsnet::router::Router>,
        boundary: ConfirmBoundary,
    ) -> Result<Self, &'static str> {
        Self::prepare_bound(
            board, query, nonce, operation, desired, now, router, boundary, None,
        )
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Independent owner query, original boundary and retained FIRST proof remain explicit"
    )]
    pub(super) fn prepare_first_reconciliation_at(
        board: Board,
        query: &Observation,
        nonce: u64,
        desired: u8,
        now: Stamp,
        router: Arc<sedsnet::router::Router>,
        boundary: ConfirmBoundary,
        binding: &super::coordinator::FirstBinding,
    ) -> Result<Self, &'static str> {
        if !binding.authorizes(query, boundary) {
            return Err("Retained FIRST binding is unavailable or stale");
        }
        Self::prepare_bound(
            board,
            query,
            nonce,
            OP_RECOVER,
            desired,
            now,
            router,
            boundary,
            Some(binding),
        )
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Independent owner query, original boundary and retained FIRST proof remain explicit"
    )]
    fn prepare_bound(
        board: Board,
        query: &Observation,
        nonce: u64,
        operation: u8,
        desired: u8,
        now: Stamp,
        router: Arc<sedsnet::router::Router>,
        boundary: ConfirmBoundary,
        first: Option<&super::coordinator::FirstBinding>,
    ) -> Result<Self, &'static str> {
        let q = &query.value;
        let desired_allowed = match operation {
            OP_RECOVER => {
                desired == 0
                    || (desired == 1 && matches!(board, Board::ActuatorBoard | Board::ValveBoard))
            }
            // The station's phase (Startup/Idle outside test fire, the fill
            // phases and Armed), on a board that advertises it,
            // from a known identity and outputs that already read safe.
            OP_RESYNC => {
                resync_board(board)
                    && crate::types::u8_to_flight_state(desired).and_then(resync_target)
                        == Some(desired)
                    && first.is_none()
                    && query.value.flags & RESYNC_IMPLEMENTATION != 0
                    && query.value.result == 0
                    && query.value.boot != u64::MAX
                    && resync_outputs_ready(board, &query.value, Some(desired))
            }
            // The FC reset from any state: FC only, to Startup, on firmware
            // that advertises it, with no pulse running (it refuses too).
            OP_RESET_ANY => {
                board == Board::FlightComputer
                    && desired == 0
                    && first.is_none()
                    && query.value.flags & FC_RESET_ANY_STATE != 0
                    && query.value.result == 0
                    && query.value.boot != u64::MAX
                    && query.value.flags & (OUTPUTS_VALID | 2) == OUTPUTS_VALID | 2
            }
            _ => false,
        };
        if index(board).is_none()
            || !desired_allowed
            || !query_domain_consistent(board, q)
            || !query.fresh(now)
            || !matches!(q.result, 0 | 7)
            || q.flags & (SUPPORTED | HARDENED) != SUPPORTED | HARDENED
            || q.issuer == 0
            || q.boot == 0 && first.is_none()
            || q.epoch == 0
            || q.epoch >= u32::MAX - 1
            || nonce == 0
            || nonce == q.nonce
            || router.sender().as_ref() != "GS"
            || !boundary.current(&router, now)
        {
            return Err("Recovery context unavailable or stale");
        }
        let expected_boot = if first.is_some() { u64::MAX } else { q.boot };
        let utc = boundary.utc;
        let mut wire = [0u8; 32];
        wire[0] = 1;
        wire[1] = operation;
        wire[2] = desired;
        wire[4..12].copy_from_slice(&nonce.to_le_bytes());
        wire[12..20].copy_from_slice(&expected_boot.to_le_bytes());
        wire[20..24].copy_from_slice(&q.epoch.to_le_bytes());
        wire[24..32].copy_from_slice(&q.issuer.to_le_bytes());
        let packet = Packet::new(
            crate::telemetry_schema::data_type(QUERY_TYPE),
            &[crate::telemetry_schema::endpoint(endpoint(board))],
            &router.sender(),
            utc,
            Arc::from(wire),
        )
        .map_err(|_| "Recovery packet preparation failed")?
        .with_time_epoch(boundary.epoch);
        Ok(Self {
            board,
            router,
            nonce,
            issuer: q.issuer,
            boot: expected_boot,
            epoch: q.epoch,
            desired,
            started: boundary.captured,
            boundary,
            packet,
            poll_ids: Vec::new(),
            terminal: None,
        })
    }

    /// SDK retransmission retains this packet. Application polling is distinct:
    /// the receiver ACKs duplicate SDK IDs without invoking its handler again.
    pub(super) fn packet(&self, now: Stamp) -> Result<&Packet, &'static str> {
        if !self.boundary.current(&self.router, now)
            || self.terminal.is_some()
            || now
                .checked_duration_since(self.started)
                .is_none_or(|age| age > QUERY_TTL)
        {
            return Err("Recovery request expired or completed");
        }
        Ok(&self.packet)
    }

    /// True for this exchange's own SDK packets: the original request or one
    /// of its polls.
    pub(super) fn owns(&self, packet_id: u64) -> bool {
        packet_id == self.packet.packet_id() || self.poll_ids.contains(&packet_id)
    }

    /// A bounded application poll has a new SDK envelope, the original
    /// application nonce/body and the ORIGINAL canonical command timestamp.
    /// No new authorization or freshness is created by polling. Admission and
    /// rate control belong to the coordinator, which must still own its fences.
    pub(super) fn poll_packet(&mut self, now: Stamp) -> Result<Packet, &'static str> {
        self.packet(now)?;
        if self.poll_ids.len() >= POLL_BUDGET {
            return Err("Recovery application poll budget exhausted");
        }
        let original = self.packet.packet_id();
        let taken = |id: u64| id == original || self.poll_ids.contains(&id);
        let packet = fresh_envelope(
            || {
                Packet::new(
                    self.packet.data_type(),
                    self.packet.endpoints(),
                    self.packet.sender(),
                    self.packet.timestamp(),
                    Arc::from(self.packet.payload()),
                )
                .map(|packet| packet.with_time_epoch(self.packet.time_epoch()))
                .map_err(|_| "Recovery poll packet preparation failed")
            },
            taken,
        )?;
        self.poll_ids.push(packet.packet_id());
        Ok(packet)
    }

    pub(super) fn observe(&mut self, packet: &Packet, now: Stamp) -> Result<Outcome, &'static str> {
        self.packet(now)?;
        let source = Board::from_sender_id(crate::types::canonical_sender_id(packet.sender()))
            .or_else(|| {
                let address = packet
                    .sender()
                    .strip_prefix("@addr:")?
                    .parse::<u32>()
                    .ok()?;
                let peer = self.router.resolve_address(address)?;
                Board::from_sender_id(crate::types::canonical_sender_id(peer.hostname.as_ref()))
            });
        if source != Some(self.board)
            || packet.data_type() != crate::telemetry_schema::data_type(STATUS_TYPE)
            || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
        {
            return Err("Wrong recovery status source/type/destination");
        }
        let row = Readback::decode(packet.payload()).ok_or("Malformed recovery status")?;
        if row.nonce != self.nonce || row.issuer != self.issuer {
            return Err("Recovery reply belongs to another intent");
        }
        // The board answered this request's nonce, so it was delivered: stop
        // the SDK's end-to-end retries of the request and its polls (they
        // were 131 of 238 BOARD_RECOVERY_REQUEST resends). The exchange's
        // own outcome and polling are unchanged.
        for id in core::iter::once(self.packet.packet_id()).chain(self.poll_ids.iter().copied()) {
            let _ = self.router.complete_reliable(id);
        }
        // Commissioning can provision generation 1 from the explicit MAX
        // sentinel. Only IO is permitted to report this first-leg transition.
        let first_identity = self.boot == u64::MAX
            && row.result == 7
            && (row.boot == 1
                || row.boot == 0 && row.flags & 0x25 == 0x25 && row.epoch == self.epoch);
        if row.boot != self.boot && !first_identity {
            return Err("Board rebooted or identity changed");
        }
        if row.flags & (SUPPORTED | HARDENED) != SUPPORTED | HARDENED {
            return Err("Hardened board capability missing");
        }
        let outcome = match row.result {
            1 if row.epoch == self.epoch => Outcome::Pending,
            // A separately selected progress result can carry a fresh snapshot
            // taken after the owner advanced the epoch. It is still NOT terminal.
            0 | 1 => {
                if self.boot == u64::MAX
                    || self.epoch.checked_add(1) != Some(row.epoch)
                    || row.state != Some(self.desired)
                    || row.flags & ABORT != 0
                {
                    return Err("Actual recovery state/epoch not confirmed");
                }
                if matches!(
                    self.board,
                    Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
                ) {
                    if row.flags & (STATE_VALID | OUTPUTS_VALID | SAFE)
                        != STATE_VALID | OUTPUTS_VALID | SAFE
                        || safe_output_mask(self.board) != Some(row.outputs)
                    {
                        return Err("Owned safe-output readback missing");
                    }
                } else if row.flags & STATE_VALID == 0 || row.flags & (OUTPUTS_VALID | SAFE) != 0 {
                    return Err("Metadata node supplied unsupported physical proof");
                }
                if row.result == 0 {
                    Outcome::Applied
                } else {
                    Outcome::Pending
                }
            }
            result => Outcome::Rejected(result),
        };
        if outcome != Outcome::Pending {
            self.terminal = Some(outcome.clone());
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
