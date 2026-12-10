//! Coordinator state: runtime, control, targets, tickets, final proofs and small admission helpers.

use super::*;

#[derive(Default)]
pub(in crate::board_recovery) struct Runtime(pub(super) Mutex<Control>);
#[derive(Default)]
pub(super) struct Control {
    pub(super) shutdown_closed: bool,
    pub(super) shutdown_failure: bool,
    pub(super) ticket: Option<Ticket>,
    pub(super) operation: Option<Value>,
    pub(super) task: Option<JoinHandle<()>>,
    /// Expected application nonce and reply inbox, one slot per board, so the
    /// concurrent per-board exchanges of one operation never see each other's
    /// replies. Indexed by `index(board)`.
    pub(super) expected: [Option<u64>; 7],
    /// The (nonce, boot, abort epoch) of the running operation's recover
    /// request to each board; cleared when the operation ends.
    pub(super) requested: [Option<(u64, u64, u32)>; 7],
    /// The admitted boundary as a network stamp (epoch, timestamp).
    pub(super) boundary: Option<crate::network_stamp::Stamp>,
    pub(super) inbox: [VecDeque<Packet>; 7],
    /// Prepares whose fresh queries are in flight (`PrepareQueries`).
    pub(super) preparing: usize,
}
#[derive(Clone)]
pub(super) struct Target {
    pub(super) board: Board,
    pub(super) desired: u8,
    /// Wire operation: RECOVER, or RESYNC to the frozen station phase.
    pub(super) operation: u8,
    pub(super) context: Readback,
    pub(super) prepared_query: Observation,
    pub(super) intent: Option<RecoveryIntent>,
    pub(super) original_first: Option<RecoveryIntent>,
    pub(super) uncertain_first: Option<RecoveryIntent>,
    pub(super) first_binding: Option<FirstBinding>,
}
/// Opaque proof derived ONLY from an actual retained, unpublished HostPending.
/// It never authorizes boot0. It preserves the original MAX intent and binds
/// the independently fresh query's actual epoch/issuer to a NEW expectedMAX.
#[derive(Clone)]
pub(in crate::board_recovery) struct FirstBinding {
    pub(super) original: RecoveryIntent,
    pub(super) uncertain: RecoveryIntent,
    pub(super) prior_boundary: crate::network_stamp::Stamp,
    pub(super) epoch: u32,
    pub(super) issuer: u64,
}
impl FirstBinding {
    pub(super) fn from_pending(
        pending: &RecoveryPending,
        board: Board,
        query: &Readback,
    ) -> Option<Self> {
        if pending.published
            || !query_domain_consistent(board, query)
            || query.boot != 0
            || query.result != 7
            || query.flags & 0x25 != 0x25
            || query.epoch == 0
            || query.epoch >= u32::MAX - 1
            || query.issuer == 0
        {
            return None;
        }
        let target = pending
            .targets
            .iter()
            .find(|target| target.board == board.sender_id() && target.boot == u64::MAX)?;
        let original = target.original_first.clone()?;
        let uncertain = match target.kind {
            RecoveryIntentKind::First => target.intent.clone(),
            RecoveryIntentKind::ReconcileFirst => target.uncertain_first.clone()?,
            RecoveryIntentKind::Normal => return None,
        };
        if original.boot() != u64::MAX
            || uncertain.boot() != u64::MAX
            || original.source() > uncertain.source()
        {
            return None;
        }
        Some(Self {
            original,
            uncertain,
            prior_boundary: pending.origin(),
            epoch: query.epoch,
            issuer: query.issuer,
        })
    }
    pub(in crate::board_recovery) fn authorizes(
        &self,
        query: &Observation,
        boundary: super::super::exchange::ConfirmBoundary,
    ) -> bool {
        query.fresh(Stamp::now())
            && query.value.boot == 0
            && query.value.result == 7
            && query.value.flags & 0x25 == 0x25
            && query.value.epoch == self.epoch
            && query.value.issuer == self.issuer
            && boundary.stamp() > self.prior_boundary
            && boundary.stamp() > self.uncertain.source()
    }
}
pub(in crate::board_recovery) fn first_uncertainty(
    pending: Option<&RecoveryPending>,
    board: Board,
    row: &Readback,
) -> bool {
    pending
        .and_then(|pending| FirstBinding::from_pending(pending, board, row))
        .is_some()
}
#[derive(Clone)]
pub(super) struct Ticket {
    pub(super) id: String,
    pub(super) principal: String,
    pub(super) backend: String,
    pub(super) mode: crate::station_mode::Mode,
    pub(super) created: WallInstant,
    pub(super) boundary: Option<super::super::exchange::ConfirmBoundary>,
    pub(super) prior_inhibition: bool,
    pub(super) token: Token,
    pub(super) clock: crate::launch_history::ClockRecord,
    pub(super) action: String,
    pub(super) phrase: String,
    pub(super) targets: Vec<Target>,
    /// Boards of an earlier unfinished recovery that this targeted retry does
    /// not include and that have not since read back healthy. Their original
    /// durable targets are kept in the new marker unchanged.
    pub(super) carried: Vec<RecoveryTarget>,
    pub(super) reset_selection: Option<super::super::scope::Selection>,
}
/// Constructed only from the dedicated final QUERY path, never from an SDK
/// acknowledgement or UI-supplied values. Validation runs inside final gate.
pub(crate) struct FinalProofs {
    pub(super) owner: u64,
    pub(super) generation: u64,
    pub(super) rows: Vec<(Board, Observation)>,
}
impl FinalProofs {
    pub(crate) fn valid_at(
        &self,
        pending: &RecoveryPending,
        generation: u64,
        now: crate::final_proof_clock::Now,
    ) -> bool {
        let now = match now {
            crate::final_proof_clock::Now::Wall(wall) => Stamp {
                wall,
                model_ms: None,
            },
            crate::final_proof_clock::Now::Model(model_ms) => Stamp {
                wall: WallInstant::now(),
                model_ms: Some(model_ms),
            },
        };
        self.owner == pending.owner
            && self.generation == generation
            && self.rows.len() == pending.targets.len()
            && pending.targets.iter().all(|target| {
                self.rows
                    .iter()
                    .filter(|(board, _)| board.sender_id() == target.board)
                    .count()
                    == 1
                    && self
                        .rows
                        .iter()
                        .find(|(board, _)| board.sender_id() == target.board)
                        .is_some_and(|(board, observation)| {
                            let row = &observation.value;
                            let physical = matches!(
                                board,
                                Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
                            );
                            observation.fresh(now)
                                && row.result == 0
                                && row.boot == target.boot
                                && target.boot != u64::MAX
                                && row.epoch == target.epoch + 1
                                && row.state == Some(target.desired)
                                && row.flags & 0x25 == 0x24
                                && if physical {
                                    row.flags & 0x1a == 0x1a
                                        && safe_output_mask(*board) == Some(row.outputs)
                                } else {
                                    row.flags & 0x1a == 0x08
                                }
                        })
            })
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prepare {
    pub(super) action: String,
    pub(super) board: Option<String>,
    pub(super) mode: Option<String>,
    #[serde(default)]
    pub(super) boards: Vec<String>,
    pub(super) backend_instance: String,
    pub(super) reset_epoch: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirm {
    pub(super) ticket: String,
    pub(super) backend_instance: String,
    pub(super) principal_context: String,
    pub(super) reset_epoch: String,
    pub(super) confirmation: String,
}
pub(crate) fn manual_utc_idle(state: &AppState) -> bool {
    state
        .board_recovery
        .coordinator
        .0
        .try_lock()
        .ok()
        .is_some_and(|control| {
            !control.shutdown_closed
                && control.ticket.is_none()
                && !control
                    .operation
                    .as_ref()
                    .is_some_and(|v| v["completed"] == false)
        })
}
/// Read-only health may resume after a confirmation expires. This does not
/// clear its ticket or relax the separate manual UTC/recovery ownership guard.
/// Serialize external QUERY admission with sealing CONFIRM. Once an operation
/// owns recovery, only its private query path may emit later verification queries.
pub(in crate::board_recovery) fn admit_external_query<T>(
    state: &AppState,
    offer: impl FnOnce() -> T,
) -> Option<T> {
    let control = state.board_recovery.coordinator.0.lock().unwrap();
    if control.shutdown_closed
        || control
            .operation
            .as_ref()
            .is_some_and(|row| row["completed"] == false)
    {
        return None;
    }
    Some(offer())
}
/// Identity of the recovery work the coordinator holds (a prepared ticket or
/// an operation, finished or not), so a caller can tell when a new one
/// starts. None while the coordinator is busy.
pub(crate) fn recovery_activity(state: &AppState) -> Option<Option<String>> {
    let control = state.board_recovery.coordinator.0.try_lock().ok()?;
    let operation = control
        .operation
        .as_ref()
        .map(|value| value["id"].to_string());
    let ticket = control.ticket.as_ref().map(|ticket| ticket.id.clone());
    Some(
        (operation.is_some() || ticket.is_some())
            .then(|| format!("operation {operation:?} ticket {ticket:?}")),
    )
}
/// Recovery PREPAREs whose own fresh queries are in flight. While any is,
/// no background, demand or Abort-confirm query may take a board's query
/// slot: one would replace the prepare's query (its reply then no longer
/// matches) or, on the AV-bay pause's resume, clear it as lost, and the
/// prepare would wait out its whole window (C-hitl-0495e79 cycle 2).
/// Held (per station) for the duration of a prepare's fresh queries.
pub(crate) struct PrepareQueries(pub(super) Arc<AppState>);
impl PrepareQueries {
    pub(crate) fn begin(state: &Arc<AppState>) -> Self {
        state.board_recovery.coordinator.0.lock().unwrap().preparing += 1;
        Self(state.clone())
    }
}
impl Drop for PrepareQueries {
    fn drop(&mut self) {
        let mut control = self.0.board_recovery.coordinator.0.lock().unwrap();
        control.preparing = control.preparing.saturating_sub(1);
    }
}
pub(crate) fn readonly_query_idle(state: &AppState) -> bool {
    state
        .board_recovery
        .coordinator
        .0
        .try_lock()
        .ok()
        .is_some_and(|control| {
            !control.shutdown_closed
                && control.preparing == 0
                && control
                    .ticket
                    .as_ref()
                    .is_none_or(|ticket| ticket.created.elapsed() >= CONFIRM_TTL)
                && !control
                    .operation
                    .as_ref()
                    .is_some_and(|value| value["completed"] == false)
        })
}
/// The newest retained recovery/manual-Stop mark as a network stamp: a new
/// boundary must be strictly newer by (epoch, timestamp), so after a network
/// clock step back a new boundary (in the newer epoch) is newer.
pub(crate) fn retained_boundary(
    state: &AppState,
) -> Result<Option<crate::network_stamp::Stamp>, &'static str> {
    let active = state
        .board_recovery
        .coordinator
        .0
        .try_lock()
        .map_err(|_| "Recovery admission busy")?
        .boundary;
    let history = state
        .launch_history
        .try_lock()
        .map_err(|_| "Recovery journal busy")?;
    let durable = history.recovery_pending().map(|marker| marker.origin());
    let ceiling = history
        .retained_manual_utc_ceiling()
        .map_err(|_| "Manual UTC journal unavailable")?;
    let attempted = state
        .manual_abort_intent
        .try_known_highwater()
        .ok_or("Manual Stop owner busy")?;
    Ok(active
        .into_iter()
        .chain(durable)
        .chain([ceiling, attempted])
        .filter(|v| v.ms != 0)
        .max())
}
pub(super) fn random() -> Result<u64, &'static str> {
    let mut bytes = [0; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Entropy unavailable")?;
    let value = u64::from_le_bytes(bytes);
    if matches!(value, 0 | u64::MAX) {
        return Err("Entropy identity unavailable");
    }
    Ok(value)
}
pub(super) fn stop_unchanged(state: &AppState, token: Token) -> bool {
    state
        .manual_abort_intent
        .admit_if_unchanged(token.manual_epoch, || {
            state
                .deferred_abort
                .admit_if_no_manual_since(token.observed_manual_epoch, || ())
        })
        .flatten()
        .is_some()
}
pub(super) fn origin_current(state: &AppState, token: Token) -> bool {
    token.generation != 0
        && token.generation != u64::MAX
        && crate::gse::automatic_generation(state) == token.generation
        && state.operator_queue.relief_epoch() == token.relief_epoch
        && stop_unchanged(state, token)
}
