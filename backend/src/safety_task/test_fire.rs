//! Test Fire's lost-board watch (to-do 212, msg182 item 9): from Idle until
//! the Fire commitment, an Actuator Board, Valve Board or Gateway that was
//! heard and has then been silent for 12 s triggers the automatic abort. The
//! boards decide by themselves at 10 s (AB closes at once, VB aborts at 10 s),
//! so the station comes after them and a board back in time is not aborted.
//! DAQ and HTFP loss do not abort here: the fill pauses for them instead.
//!
//! The decision is the one every automatic abort passes
//! ([`crate::gse::decide_liveness_abort`]): it refuses from the Launch press
//! (Fire commitment) on, in Startup, while another abort is latched and while
//! a reset or recovery is open. The thread here only submits the loss.
use super::*;

const BOARDS: [Board; 3] = [Board::GatewayBoard, Board::ValveBoard, Board::ActuatorBoard];
/// The packet-silence warning, display only, as in Normal.
const NO_PACKETS_MS: u64 = 10_000;

/// One run of the watch. `after_abort`: as in [`safety_loop`], a board must
/// be heard in this run before it can be lost.
pub(super) async fn run(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    shutdown: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
    after_abort: bool,
) -> SafetyExit {
    let stop = WatchStop::new();
    let (tx, mut done) = tokio::sync::oneshot::channel();
    let (updates, mut status) = tokio::sync::watch::channel(0u8);
    let worker = {
        let (state, router, stop) = (state.clone(), router.clone(), stop.0.clone());
        crate::runtime_mode::spawn_thread("safety_abort", move || {
            let _ = tx.send(watch(&state, &router, &stop, token, after_abort, updates));
        })
    };
    if let Err(error) = worker {
        log::error!("Could not start the Test Fire disconnect watch: {error}");
        sleep(Duration::from_secs(1)).await;
        return SafetyExit::ModeChanged;
    }
    let mut last_warning = 0;
    let mut notice = None;
    let exit = loop {
        tokio::select! {
            biased;
            _ = shutdown.recv() => break SafetyExit::Shutdown,
            result = &mut done => match result {
                Ok(Ok((reason, sent))) => {
                    report_abort(state, &reason, &sent);
                    break SafetyExit::Claimed;
                }
                Ok(Err(exit)) => break exit,
                Err(_) => {
                    log::error!("Test Fire disconnect watch exited unexpectedly");
                    sleep(Duration::from_secs(1)).await;
                    break SafetyExit::ModeChanged;
                }
            },
            Ok(()) = status.changed() => {
                let stage = state.local_flight_state_snapshot();
                if token.is_current() && liveness_abort_allowed_in_state(stage) {
                    update_notice(state, *status.borrow_and_update(), &mut notice);
                    packet_warning(state, &mut last_warning);
                } else {
                    update_notice(state, 0, &mut notice);
                    last_warning = 0;
                }
            }
        }
    };
    if let Some((_, id)) = notice {
        state.dismiss_notification(id);
    }
    exit
}

/// Display and log only: nothing heard for 10 s, again every 10 s.
fn packet_warning(state: &AppState, last: &mut u64) {
    let now = get_current_timestamp_ms();
    let last_packet = state.last_packet_received_ms();
    if last_packet != 0 && now.saturating_sub(last_packet) <= NO_PACKETS_MS {
        *last = 0;
    } else if *last == 0 || now.saturating_sub(*last) >= NO_PACKETS_MS {
        emit_warning(
            state,
            "Warning: No telemetry packets received for 10 seconds!",
        );
        *last = now;
    }
}

/// Names the control boards the watch cannot lose yet (never heard in this
/// run). Display only; it holds no board table and sends nothing.
fn update_notice(state: &AppState, waiting: u8, shown: &mut Option<(u8, u64)>) {
    if shown.map_or(0, |(mask, _)| mask) == waiting {
        return;
    }
    if let Some((_, id)) = shown.take() {
        state.dismiss_notification(id);
    }
    if waiting != 0 {
        let names = BOARDS
            .iter()
            .enumerate()
            .filter(|(i, _)| waiting & (1 << i) != 0)
            .map(|(_, board)| board.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!("Disconnects are not watched until heard: {names}.");
        *shown = Some((waiting, state.add_notification_with_persistence(text, true)));
    }
}

fn watch(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    stop: &(std::sync::Mutex<bool>, std::sync::Condvar),
    token: crate::runtime_mode::ModeToken,
    after_abort: bool,
    updates: tokio::sync::watch::Sender<u8>,
) -> Result<(SafetyAbortReason, AbortSent), SafetyExit> {
    // Boards that can be lost: at a start every board ever heard; after an
    // abort only those heard again since.
    let mut armed = 0u8;
    loop {
        {
            let stopped = stop.0.lock().unwrap();
            let (stopped, _) = stop
                .1
                .wait_timeout_while(stopped, Duration::from_millis(500), |v| !*v)
                .unwrap();
            if *stopped || !token.is_current() {
                return Err(SafetyExit::ModeChanged);
            }
        }
        // Another automatic abort or a recovery since this run started: the
        // supervisor starts a new run once it has ended.
        if !crate::gse::automatic_abort_ended(state) {
            return Err(SafetyExit::Claimed);
        }
        let stage = state.local_flight_state_snapshot();
        let lost = lost_board(state, &mut armed, after_abort, stage);
        if let Some(reason) = lost.filter(|_| liveness_abort_allowed_in_state(stage))
            && let SafetyDispatch::Claimed(sent) =
                dispatch_safety_abort_reason(state, router, &reason, token)
        {
            return Ok((reason, sent));
        }
        updates.send_replace(((1 << BOARDS.len()) - 1) & !armed);
        #[cfg(test)]
        state
            .gse
            .abort
            .cycles
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

fn lost_board(
    state: &AppState,
    armed: &mut u8,
    after_abort: bool,
    stage: FlightState,
) -> Option<SafetyAbortReason> {
    if crate::flight_sim::sim_mode_enabled() {
        return None;
    }
    let now_ms = get_current_timestamp_ms();
    let model_now_ms = crate::simulation_clock_ms();
    let boards = state.board_status.lock().unwrap();
    let mut lost = None;
    for (index, board) in BOARDS.into_iter().enumerate() {
        let Some(status) = boards.get(&board) else {
            continue;
        };
        let Some(age) = safety_liveness_age_ms(
            now_ms,
            status.last_seen_ms,
            model_now_ms,
            status.last_seen_model_ms,
        ) else {
            continue;
        };
        let bit = 1 << index;
        if !after_abort || age < BOARD_TIMEOUT_MS {
            *armed |= bit;
        }
        if lost.is_none()
            && *armed & bit != 0
            && age >= BOARD_TIMEOUT_MS
            && let Some(last_seen_ms) = status.last_seen_ms
        {
            lost = Some(SafetyAbortReason::BoardOffline {
                board: board.sender_id(),
                selected_state: stage,
                selected_wall_ms: now_ms,
                last_observation_wall_ms: last_seen_ms,
                observation_wall_age_ms: now_ms.saturating_sub(last_seen_ms),
                decision_clock_basis: if model_now_ms.is_some() {
                    "model"
                } else {
                    "wall"
                },
                decision_age_ms: age,
                selected_model_ms: model_now_ms,
                last_observation_model_ms: status.last_seen_model_ms,
                observation_instant_age_ms: status
                    .last_seen_instant
                    .map(|seen| seen.elapsed().as_millis().min(u64::MAX as u128) as u64),
                offline_detection_threshold_ms: BOARD_TIMEOUT_MS,
                abort_trigger_threshold_ms: BOARD_TIMEOUT_MS,
            });
        }
    }
    lost
}
