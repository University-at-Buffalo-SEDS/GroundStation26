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

/// One run of the watch. Which boards it may lose: [`super::armed`].
pub(super) async fn run(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    shutdown: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
    start: super::Start<'_>,
) -> SafetyExit {
    let stop = WatchStop::new();
    let (tx, mut done) = tokio::sync::oneshot::channel();
    let (updates, mut status) = tokio::sync::watch::channel(Unwatched::default());
    let armed =
        super::armed::Armed::at_start(state, start.lost_after_launch, start.after_own_abort);
    let worker = {
        let (state, router, stop) = (state.clone(), router.clone(), stop.0.clone());
        crate::runtime_mode::spawn_thread("safety_abort", move || {
            let _ = tx.send(watch(&state, &router, &stop, token, armed, updates));
        })
    };
    if let Err(error) = worker {
        log::error!("Could not start the Test Fire disconnect watch: {error}");
        sleep(Duration::from_secs(1)).await;
        return SafetyExit::ModeChanged;
    }
    let mut last_warning = 0;
    let mut never_heard = super::armed::Notice::never_heard(state);
    let mut after_launch = super::armed::Notice::after_launch(state);
    loop {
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
                let unwatched = status.borrow_and_update().clone();
                after_launch.show(if token.is_current() { &unwatched.after_launch } else { &[] });
                if token.is_current() && liveness_abort_allowed_in_state(stage) {
                    never_heard.show(&unwatched.never_heard);
                    packet_warning(state, &mut last_warning);
                } else {
                    never_heard.show(&[]);
                    last_warning = 0;
                }
            }
        }
    }
}

/// The control boards the watch cannot lose now, for the notices.
#[derive(Clone, Default)]
struct Unwatched {
    /// Not heard since the station started.
    never_heard: Vec<Board>,
    /// Went down after a launch, not heard since.
    after_launch: Vec<Board>,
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

fn watch(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    stop: &(std::sync::Mutex<bool>, std::sync::Condvar),
    token: crate::runtime_mode::ModeToken,
    mut armed: super::armed::Armed,
    updates: tokio::sync::watch::Sender<Unwatched>,
) -> Result<(SafetyAbortReason, AbortSent), SafetyExit> {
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
            return Err(SafetyExit::Paused);
        }
        let stage = state.local_flight_state_snapshot();
        armed.update(state);
        let lost = lost_board(state, &armed, stage);
        if let Some(reason) = lost.filter(|_| liveness_abort_allowed_in_state(stage))
            && let SafetyDispatch::Claimed(sent) =
                dispatch_safety_abort_reason(state, router, &reason, token)
        {
            return Ok((reason, sent));
        }
        let never_heard = {
            let boards = state.board_status.lock().unwrap();
            BOARDS
                .into_iter()
                .filter(|board| boards.get(board).is_none_or(|s| s.last_seen_ms.is_none()))
                .collect()
        };
        let after_launch = BOARDS
            .into_iter()
            .filter(|board| armed.lost_after_launch(board))
            .collect();
        // Every check: the packet warning runs on each.
        updates.send_replace(Unwatched {
            never_heard,
            after_launch,
        });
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
    armed: &super::armed::Armed,
    stage: FlightState,
) -> Option<SafetyAbortReason> {
    if crate::flight_sim::sim_mode_enabled() {
        return None;
    }
    let now_ms = get_current_timestamp_ms();
    let model_now_ms = crate::simulation_clock_ms();
    let boards = state.board_status.lock().unwrap();
    let mut lost = None;
    for board in BOARDS {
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
        if lost.is_none()
            && armed.contains(&board)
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
