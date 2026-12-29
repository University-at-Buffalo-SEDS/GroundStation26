use crate::abort_input::{self, AbortInputMonitor, BiasedInputLine, GpioLine};
use crate::gpio::Trigger;
use crate::sequences::{ActionPolicyMsg, BlinkMode};
use crate::state::AppState;
use crate::types::TelemetryCommand;
use crate::web::emit_notification_warning;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

mod leds;
pub(crate) use leds::*;

//####################################################################
// The values assigned here are GPIO pin numbers on the Raspberry Pi
//####################################################################
pub const IGNITER_PIN: u8 = 5;
pub const IGNITER_PIN_LED: u8 = 0;

pub const LAUNCH_ARM_PIN: u8 = 8;
#[allow(dead_code)]
pub const ALL_BUTTONS_ENABLE_PIN: u8 = 9;

pub const ABORT_PIN: u8 = 7;
pub const ABORT_PIN_LED: u8 = 1;

pub const LAUNCH_PIN: u8 = 25;
pub const LAUNCH_PIN_LED: u8 = 10;

pub const DUMP_PIN: u8 = 12;
pub const DUMP_PIN_LED: u8 = 16;

pub const RETRACT_PIN: u8 = 22;
pub const RETRACT_PIN_LED: u8 = 27;

pub const PILOT_VALVE_PIN: u8 = 13;
pub const PILOT_VALVE_LED: u8 = 6;

pub const NITROGEN_TANK_VALVE_PIN: u8 = 23;
pub const NITROGEN_TANK_VALVE_LED: u8 = 18;

pub const NITROUS_TANK_VALVE_PIN: u8 = 17;
pub const NITROUS_TANK_VALVE_LED: u8 = 4;

pub const NORMALLY_OPEN_PIN: u8 = 20;
pub const NORMALLY_OPEN_LED: u8 = 21;

pub const WARNING_ACK_PIN: u8 = 26;
pub const MASTER_ALARM_LED: u8 = 19;
pub const MASTER_ALARM_BUZZER: u8 = 24;

const LED_FRAME_MS: u64 = 16;
const LED_DISABLED_BRIGHTNESS: f64 = 0.0;
const ABORT_POLL_INTERVAL_MS: u64 = 10;
const ABORT_DISPATCH_DEBOUNCE_MS: u64 = 250;
static LAST_ABORT_DISPATCH: Mutex<Option<Instant>> = Mutex::new(None);

//####################################################################

#[derive(Clone, Copy, Debug, Default)]
struct AllowedActions {
    launch: bool,
    dump: bool,
    igniter: bool,
    normally_open: bool,
    pilot: bool,
    nitrogen: bool,
    nitrous: bool,
    fill_lines: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlarmSeverity {
    Warning,
    Error,
}

pub fn setup_gpio_panel(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    let gpio = state.gpio.clone();
    let allowed = Arc::new(Mutex::new(AllowedActions::default()));

    // Inputs (buttons). The abort input's bias is written explicitly and the
    // log reports the bias read back from the pad, not the intent.
    let mut abort_monitor = AbortInputMonitor::new(
        abort_input::ABORT_INPUT_BIAS,
        abort_input::ABORT_ACTIVE_HIGH,
    );
    let abort_line = GpioLine {
        gpio: &gpio,
        pin: ABORT_PIN,
    };
    let reports = abort_monitor.open(&abort_line)?;
    publish_abort_input_reports(&state, reports);
    gpio.setup_input_pin(LAUNCH_PIN)?;
    gpio.setup_input_pin(IGNITER_PIN)?;
    gpio.setup_input_pin(LAUNCH_ARM_PIN)?;
    gpio.setup_input_pin(ALL_BUTTONS_ENABLE_PIN)?;
    gpio.setup_input_pin(DUMP_PIN)?;
    gpio.setup_input_pin(NORMALLY_OPEN_PIN)?;
    gpio.setup_input_pin(PILOT_VALVE_PIN)?;
    gpio.setup_input_pin(NITROGEN_TANK_VALVE_PIN)?;
    gpio.setup_input_pin(NITROUS_TANK_VALVE_PIN)?;
    gpio.setup_input_pin(RETRACT_PIN)?;
    gpio.setup_input_pin(WARNING_ACK_PIN)?;

    // Outputs (LEDs only)
    gpio.setup_led_pin(IGNITER_PIN_LED)?;
    gpio.setup_led_pin(ABORT_PIN_LED)?;
    gpio.setup_led_pin(LAUNCH_PIN_LED)?;
    gpio.setup_led_pin(DUMP_PIN_LED)?;
    gpio.setup_led_pin(NORMALLY_OPEN_LED)?;
    gpio.setup_led_pin(RETRACT_PIN_LED)?;
    gpio.setup_led_pin(PILOT_VALVE_LED)?;
    gpio.setup_led_pin(NITROGEN_TANK_VALVE_LED)?;
    gpio.setup_led_pin(NITROUS_TANK_VALVE_LED)?;
    gpio.setup_led_pin(MASTER_ALARM_LED)?;
    gpio.setup_output_pin(MASTER_ALARM_BUZZER)?;

    setup_callbacks(&state, allowed.clone())?;

    // Startup self-check after the edge-event line request.
    let reports = abort_monitor.self_check(&abort_line, Instant::now());
    publish_abort_input_reports(&state, reports);
    spawn_abort_poll_thread(state.clone(), abort_monitor);

    spawn_gpio_led_thread(state, allowed);

    Ok(())
}

fn setup_callbacks(
    state: &Arc<AppState>,
    allowed: Arc<Mutex<AllowedActions>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let tx = state.cmd_tx.clone();
    let gpio = state.gpio.clone();
    let debounce = Duration::from_millis(50);

    let abort_intent = state.manual_abort_intent.clone();
    let abort_ingress = state.control_ingress.clone();
    gpio.setup_callback_input_pin(ABORT_PIN, Trigger::RisingEdge, debounce, move |is_high| {
        log::info!("GPIO abort button interrupt on BCM GPIO {ABORT_PIN}: is_high={is_high}");
        if !is_high {
            log::warn!("GPIO abort button interrupt ignored because active-high input is low");
            return;
        }

        let _ = abort_ingress.run_sync(|| dispatch_gpio_abort(&abort_intent, "interrupt"));
    })?;

    let allowed_launch = allowed.clone();
    let tx_launch = tx.clone();
    let state_launch = state.clone();
    let gpio_launch = gpio.clone();
    gpio.setup_callback_input_pin(LAUNCH_PIN, Trigger::RisingEdge, debounce, move |is_high| {
        if !is_high {
            return;
        }
        // Capture before any policy/GSE wait so reset cannot mint a fresh token
        // for an earlier physical button press.
        let generation = crate::gse::capture_operator_origin(&state_launch).unwrap_or(0);
        let launch_revision =
            crate::board_abort::capture_launch_revision(&state_launch, &TelemetryCommand::Launch);
        let cold_edge = crate::gse::cold_flow::panel_edge(&state_launch, generation);
        if cold_edge.is_none() && !allowed_launch.lock().unwrap().launch {
            return;
        }
        if crate::runtime_mode::is_hitl()
            && state_launch.hitl_button_interlock_enabled()
            && !is_input_enabled(&gpio_launch, ALL_BUTTONS_ENABLE_PIN)
        {
            emit_notification_warning(
                &state_launch,
                "Ignored launch button press: button interlock is enabled".to_string(),
            );
            return;
        }
        let launch_interlock_ok = if crate::runtime_mode::is_hitl() {
            if state_launch.hitl_launch_interlock_enabled() {
                is_input_enabled(&gpio_launch, LAUNCH_ARM_PIN)
            } else {
                true
            }
        } else {
            is_input_enabled(&gpio_launch, LAUNCH_ARM_PIN)
        };
        if !launch_interlock_ok {
            emit_notification_warning(
                &state_launch,
                "Ignored launch button press: launch arm signal is not enabled".to_string(),
            );
            return;
        }
        if let Some(edge) = cold_edge {
            let _ = queue_cold_flow_panel_edge(&tx_launch, edge);
            return;
        }
        let launch_command = if crate::runtime_mode::is_hitl() {
            if state_launch.hitl_physical_launch_uses_ground_station() {
                TelemetryCommand::GroundStationLaunch
            } else {
                TelemetryCommand::Launch
            }
        } else if crate::runtime_mode::is_test_fire() {
            TelemetryCommand::GroundStationLaunch
        } else {
            TelemetryCommand::Launch
        };

        // The press holds station mode changes from here (launch_mode_gate).
        let launch_hold = match state_launch.launch_mode_gate.admit() {
            Ok(hold) => {
                // Valves and igniter by hand are locked from here; only a
                // newer ABORT press ends that (launch_lock).
                crate::launch_lock::begin(&state_launch);
                hold
            }
            Err(reason) => {
                emit_notification_warning(
                    &state_launch,
                    format!("Ignored launch button press: {reason}"),
                );
                return;
            }
        };
        if tx_launch
            .try_send(TelemetryCommand::QueuedOperator {
                launch_hold: Some(launch_hold),
                recovery_origin: None,
                launch_revision,
                plumbing_origin: None,
                generation,
                command: Box::new(launch_command),
            })
            .is_err()
        {
            eprintln!("GPIO launch button: failed to send command");
        }
    })?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        IGNITER_PIN,
        |a| a.igniter,
        TelemetryCommand::Igniter,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        DUMP_PIN,
        |a| a.dump,
        TelemetryCommand::Dump,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        NORMALLY_OPEN_PIN,
        |a| a.normally_open,
        TelemetryCommand::NormallyOpen,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        PILOT_VALVE_PIN,
        |a| a.pilot,
        TelemetryCommand::Pilot,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        NITROGEN_TANK_VALVE_PIN,
        |a| a.nitrogen,
        TelemetryCommand::Nitrogen,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx.clone(),
        NITROUS_TANK_VALVE_PIN,
        |a| a.nitrous,
        TelemetryCommand::Nitrous,
        debounce,
    )?;
    setup_button_callback(
        state.clone(),
        gpio.clone(),
        allowed.clone(),
        tx,
        RETRACT_PIN,
        |a| a.fill_lines,
        TelemetryCommand::RetractPlumbing,
        debounce,
    )?;

    let state_warning_ack = state.clone();
    gpio.setup_callback_input_pin(
        WARNING_ACK_PIN,
        Trigger::RisingEdge,
        debounce,
        move |is_high| {
            if !is_high {
                return;
            }
            let now_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
            state_warning_ack.acknowledge_alerts_through(now_ms, now_ms);
            crate::alert_history::save_acks_blocking(&state_warning_ack);
        },
    )?;

    Ok(())
}

fn publish_abort_input_reports(state: &AppState, reports: Vec<abort_input::Report>) {
    for report in reports {
        match report {
            abort_input::Report::Info(message) => log::info!("{message}"),
            abort_input::Report::Warning(message) => {
                log::warn!("{message}");
                crate::web::emit_warning(state, message);
            }
        }
    }
}

fn spawn_abort_poll_thread(state: Arc<AppState>, mut monitor: AbortInputMonitor) {
    let gpio = state.gpio.clone();
    let mut shutdown_rx = state.shutdown_subscribe();
    let _ = thread::Builder::new()
        .name("gpio_abort_poll".to_string())
        .spawn(move || {
            log::info!(
                "GPIO abort polling fallback started on BCM GPIO {ABORT_PIN}; active-high; bias self-check every {} ms",
                abort_input::SELF_CHECK_INTERVAL.as_millis()
            );
            let line = GpioLine {
                gpio: &gpio,
                pin: ABORT_PIN,
            };
            let mut last_level: Option<bool> = None;
            let mut next_bias_check = Instant::now() + abort_input::SELF_CHECK_INTERVAL;
            loop {
                match shutdown_rx.try_recv() {
                    Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
                }

                let now = Instant::now();
                let level = line.read_level();
                if let Ok(is_high) = level
                    && last_level != Some(is_high)
                {
                    log::info!(
                        "GPIO abort poll level changed on BCM GPIO {ABORT_PIN}: is_high={is_high}"
                    );
                    if is_high {
                        let _=state.control_ingress.run_sync(|| dispatch_gpio_abort(&state.manual_abort_intent,"polling fallback"));
                    }
                    last_level = Some(is_high);
                }
                // A failed read re-requests the line with the bias written again.
                publish_abort_input_reports(&state, monitor.observe_level(&line, now, &level));
                if now >= next_bias_check {
                    next_bias_check = now + abort_input::SELF_CHECK_INTERVAL;
                    publish_abort_input_reports(&state, monitor.check_bias(&line));
                }

                thread::sleep(Duration::from_millis(ABORT_POLL_INTERVAL_MS));
            }
            log::info!("GPIO abort polling fallback stopped");
        });
}

fn admit_abort_edge(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|previous| {
        now.saturating_duration_since(previous) < Duration::from_millis(ABORT_DISPATCH_DEBOUNCE_MS)
    }) {
        return false;
    }
    *last = Some(now);
    true
}

fn dispatch_gpio_abort(
    intent: &crate::manual_abort_intent::ManualAbortIntent,
    source: &'static str,
) {
    let admitted = {
        let mut last = LAST_ABORT_DISPATCH
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        admit_abort_edge(&mut last, Instant::now())
    };
    if !admitted {
        log::info!("GPIO abort button {source}: duplicate edge ignored by monotonic debounce");
        return;
    }
    // Physical Stop never waits for ordinary queue capacity or GSE/DB work.
    // Retention is not a claim of radio delivery or physical safe-state proof.
    let epoch = intent.request();
    log::info!(
        "GPIO abort button {source}: manual Abort retained epoch={epoch}; board readback pending"
    );
}

/// Shared by the real callback and its native command-spy fixture. No hardware
/// operations or fallback command are performed by this edge sender.
#[expect(
    clippy::result_large_err,
    reason = "Retain the original rejected command without allocating during control-queue backpressure"
)]
pub(crate) fn queue_cold_flow_panel_edge(
    tx: &mpsc::Sender<TelemetryCommand>,
    edge: crate::gse::cold_flow::PanelIntent,
) -> Result<(), mpsc::error::TrySendError<TelemetryCommand>> {
    tx.try_send(TelemetryCommand::ColdFlowPanelRelease {
        key: edge.key,
        generation: edge.generation,
        awaiting_at_edge: edge.awaiting_at_edge,
    })
}
#[expect(
    clippy::result_large_err,
    reason = "Retain the original rejected command without allocating during control-queue backpressure"
)]
fn queue_gpio_command(
    tx: &mpsc::Sender<TelemetryCommand>,
    generation: u64,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
    command: TelemetryCommand,
) -> Result<(), mpsc::error::TrySendError<TelemetryCommand>> {
    tx.try_send(TelemetryCommand::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        launch_revision,
        plumbing_origin,
        generation,
        command: Box::new(command),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_abort_is_retained_when_ordinary_queue_is_full_or_closed() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(TelemetryCommand::Postinit).unwrap();
        let intent = crate::manual_abort_intent::ManualAbortIntent::default();
        // Exercise the production edge dispatcher, not a substitute channel.
        *LAST_ABORT_DISPATCH.lock().unwrap() = None;
        dispatch_gpio_abort(&intent, "test edge");
        assert_eq!(intent.pending_epoch(), Some(1));
        assert!(matches!(rx.try_recv(), Ok(TelemetryCommand::Postinit)));
        drop(rx);
        *LAST_ABORT_DISPATCH.lock().unwrap() = None;
        dispatch_gpio_abort(&intent, "test closed channel");
        assert_eq!(intent.pending_epoch(), Some(2));
    }

    #[test]
    fn physical_abort_debounce_uses_elapsed_time_and_does_not_slide_on_bounce() {
        let start = Instant::now();
        let mut last = None;
        assert!(admit_abort_edge(&mut last, start));
        assert!(!admit_abort_edge(
            &mut last,
            start + Duration::from_millis(249)
        ));
        assert!(admit_abort_edge(
            &mut last,
            start + Duration::from_millis(250)
        ));
        // No wall-clock or network UTC value participates in this decision.
        assert!(!admit_abort_edge(
            &mut last,
            start + Duration::from_millis(251)
        ));
        assert!(admit_abort_edge(
            &mut last,
            start + Duration::from_millis(500)
        ));
    }

    #[tokio::test]
    async fn queued_physical_launch_and_valve_intents_do_not_cross_reset_generation() {
        let state = crate::state::tests::test_app_state().await;
        let (tx, mut rx) = mpsc::channel(4);
        let generation = crate::gse::automatic_generation(&state);
        queue_gpio_command(&tx, generation, None, Some(0), TelemetryCommand::Launch).unwrap();
        queue_gpio_command(&tx, generation, None, None, TelemetryCommand::Nitrogen).unwrap();
        // The actual command-worker lease checks the token after reset; this
        // test isolates physical admission, without issuing a board reset.
        state
            .automatic_generation
            .store(generation + 1, Ordering::Release);
        for expected in [TelemetryCommand::Launch, TelemetryCommand::Nitrogen] {
            let TelemetryCommand::QueuedOperator {
                generation: captured,
                command,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("physical command must retain its admission generation");
            };
            assert_eq!(
                std::mem::discriminant(&*command),
                std::mem::discriminant(&expected)
            );
            assert!(crate::gse::claim_operator_dispatch(&state, captured).is_none());
        }
        queue_gpio_command(
            &tx,
            crate::gse::automatic_generation(&state),
            None,
            None,
            TelemetryCommand::Postinit,
        )
        .unwrap();
        let TelemetryCommand::QueuedOperator { generation, .. } = rx.try_recv().unwrap() else {
            panic!("expected operator envelope");
        };
        assert!(crate::gse::claim_operator_dispatch(&state, generation).is_some());
    }

    #[tokio::test]
    async fn panel_mirror_tracks_grouped_and_manual_button_meanings() {
        let state = crate::state::tests::test_app_state().await;
        for (grouped, expected) in [
            (
                true,
                [
                    "ValveSelfTest",
                    "PauseFill",
                    "CancelFill",
                    "NitrogenTest",
                    "StartFill",
                ],
            ),
            (
                false,
                ["Pilot", "NormallyOpen", "Dump", "Nitrogen", "Nitrous"],
            ),
        ] {
            state.gse.lock().unwrap().engine.config.grouped_panel = grouped;
            let value = panel_indicators(&state);
            let controls = value["controls"].as_array().unwrap();
            assert_eq!(controls.len(), 9);
            for (control, command) in controls.iter().take(5).zip(expected) {
                assert_eq!(control["command"], command);
                assert!((0.0..=1.0).contains(&control["brightness"].as_f64().unwrap()));
            }
            assert_eq!(controls[5]["action"], "QD retract");
            assert_eq!(controls[8]["command"], "Abort");
        }
    }
}

#[cfg(test)]
mod fill_recording_tests {
    use super::*;
    #[tokio::test]
    async fn actual_grouped_gpio_callback_queue_rechecks_key_and_never_logs_manual_nitrous() {
        if crate::operator_queue::isolated_case(
            module_path!(),
            "actual_grouped_gpio_callback_queue_rechecks_key_and_never_logs_manual_nitrous",
        ) {
            return;
        }
        let f = crate::fill_recording::tests::Fixture::new_phase(true, gse_sequence::Phase::Paused)
            .await;
        f.state.gse.lock().unwrap().engine.config.grouped_panel = true;
        let allowed = Arc::new(Mutex::new(AllowedActions {
            nitrous: true,
            ..Default::default()
        }));
        let (tx, mut rx) = mpsc::channel(4);
        f.state
            .gpio
            .setup_input_pin(NITROUS_TANK_VALVE_PIN)
            .unwrap();
        f.state
            .gpio
            .set_input_for_test(ALL_BUTTONS_ENABLE_PIN, true);
        setup_button_callback(
            f.state.clone(),
            f.state.gpio.clone(),
            allowed.clone(),
            tx,
            NITROUS_TANK_VALVE_PIN,
            |a| a.nitrous,
            TelemetryCommand::Nitrous,
            Duration::from_millis(50),
        )
        .unwrap();
        f.state
            .gpio
            .trigger_input_for_test(NITROUS_TANK_VALVE_PIN, true);
        let old = rx.recv().await.unwrap();
        let (arrived, release) =
            crate::telemetry_task::recording_owner::test_hooks::hold_after_open(&f.state);
        assert!(crate::fill_recording::dispatch_queued(&f.state, &old));
        tokio::task::spawn_blocking(move || arrived.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
        allowed.lock().unwrap().nitrous = false;
        release.send(()).unwrap();
        for _ in 0..100 {
            if f.files().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(f.files().is_empty());
        f.pump();
        assert!(f.sent.lock().unwrap().is_empty());
        allowed.lock().unwrap().nitrous = true;
        // Reviving the policy cannot revive this canceled original edge.
        assert!(crate::fill_recording::dispatch_queued(&f.state, &old));
        tokio::time::sleep(Duration::from_millis(55)).await;
        assert!(f.files().is_empty());
        f.state
            .gpio
            .trigger_input_for_test(NITROUS_TANK_VALVE_PIN, true);
        assert!(crate::fill_recording::dispatch_queued(
            &f.state,
            &rx.recv().await.unwrap()
        ));
        for _ in 0..100 {
            if f.state.recording_status_snapshot().mode
                == crate::telemetry_db::RecordingModeWire::Recording
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(f.files().len(), 1);
        f.pump();
        assert!(f.sent.lock().unwrap().is_empty());
        let path = f.state.recording_status_snapshot().db_path;
        f.state.gse.lock().unwrap().engine.config.grouped_panel = false;
        f.state
            .gpio
            .trigger_input_for_test(NITROUS_TANK_VALVE_PIN, true);
        let manual = rx.recv().await.unwrap();
        assert!(
            matches!(&manual, TelemetryCommand::QueuedOperator {command,..} if matches!(command.as_ref(),TelemetryCommand::Nitrous))
        );
        assert!(!crate::fill_recording::dispatch_queued(&f.state, &manual));
        assert_eq!(f.state.recording_status_snapshot().db_path, path);
        assert_eq!(f.files().len(), 1);
    }
}

#[cfg(test)]
mod panel_control_tests {
    use super::*;
    use crate::panel_control::{PanelMode, set};
    use crate::types::FlightState;

    fn sent(rx: &mut mpsc::Receiver<TelemetryCommand>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(TelemetryCommand::QueuedOperator { command, .. }) = rx.try_recv() {
            out.push(crate::sequences::command_name(&command).to_string());
        }
        out
    }

    fn install(
        state: &Arc<AppState>,
        gpio: &Arc<crate::gpio::GpioPins>,
        allowed: &Arc<Mutex<AllowedActions>>,
        tx: &mpsc::Sender<TelemetryCommand>,
    ) {
        type Gate = fn(&AllowedActions) -> bool;
        let buttons: [(u8, Gate, TelemetryCommand); 4] = [
            (PILOT_VALVE_PIN, |a| a.pilot, TelemetryCommand::Pilot),
            (DUMP_PIN, |a| a.dump, TelemetryCommand::Dump),
            (
                NORMALLY_OPEN_PIN,
                |a| a.normally_open,
                TelemetryCommand::NormallyOpen,
            ),
            (IGNITER_PIN, |a| a.igniter, TelemetryCommand::Igniter),
        ];
        for (pin, gate, cmd) in buttons {
            gpio.setup_input_pin(pin).unwrap();
            setup_button_callback(
                state.clone(),
                gpio.clone(),
                allowed.clone(),
                tx.clone(),
                pin,
                gate,
                cmd,
                Duration::from_millis(50),
            )
            .unwrap();
        }
    }

    fn press_all(gpio: &crate::gpio::GpioPins) {
        for pin in [PILOT_VALVE_PIN, DUMP_PIN, NORMALLY_OPEN_PIN, IGNITER_PIN] {
            gpio.trigger_input_for_test(pin, true);
        }
    }

    #[tokio::test]
    async fn presses_follow_the_admin_choice_through_the_same_gates() {
        let state = crate::state::tests::test_app_state().await;
        *state.state.lock().unwrap() = FlightState::Idle;
        state.gse.lock().unwrap().engine.config.grouped_panel = true;
        let gpio = crate::gpio::GpioPins::new_isolated();
        let allowed = Arc::new(Mutex::new(AllowedActions {
            pilot: true,
            dump: true,
            normally_open: true,
            igniter: true,
            ..Default::default()
        }));
        let (tx, mut rx) = mpsc::channel(16);
        install(&state, &gpio, &allowed, &tx);

        // Station default (grouped): sequences.
        press_all(&gpio);
        assert_eq!(
            sent(&mut rx),
            ["ValveSelfTest", "CancelFill", "PauseFill", "Igniter"]
        );
        set(&state, Some(PanelMode::Valves), None).unwrap();
        press_all(&gpio);
        assert_eq!(sent(&mut rx), ["Pilot", "Dump", "NormallyOpen", "Igniter"]);
        state.gse.lock().unwrap().engine.config.grouped_panel = false;
        set(&state, Some(PanelMode::Sequences), None).unwrap();
        press_all(&gpio);
        assert_eq!(
            sent(&mut rx),
            ["ValveSelfTest", "CancelFill", "PauseFill", "Igniter"]
        );

        // The action-policy gate still decides: a closed gate sends nothing.
        *allowed.lock().unwrap() = AllowedActions::default();
        press_all(&gpio);
        assert!(sent(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn the_gate_and_led_follow_the_mapped_command() {
        for (mode, launch_only) in [
            (crate::station_mode::Mode::Hitl, true),
            (crate::station_mode::Mode::Hitl, false),
            (crate::station_mode::Mode::Normal, true),
        ] {
            let _mode = crate::runtime_mode::test_support::thread_mode(mode);
            let state = crate::state::tests::test_app_state().await;
            *state.state.lock().unwrap() = FlightState::Idle;
            state.gse.lock().unwrap().engine.config.grouped_panel = false;
            state.set_action_policy(crate::sequences::default_action_policy());
            crate::sequence_access::set(&state, launch_only, None).unwrap();
            set(&state, Some(PanelMode::Sequences), None).unwrap();
            crate::sequences::refresh_action_policy_projection(&state);
            let policy = state.action_policy_snapshot();
            let control = |cmd: &str| policy.controls.iter().find(|c| c.cmd == cmd).cloned();
            let allowed = allowed_from_policy(&state, &policy);
            let self_test = control("ValveSelfTest");
            // The Pilot button's gate is exactly the ValveSelfTest control.
            assert_eq!(
                allowed.pilot,
                self_test.as_ref().is_some_and(|c| c.enabled),
                "{mode:?}"
            );
            if mode == crate::station_mode::Mode::Hitl && launch_only {
                let self_test = self_test.expect("ValveSelfTest control is published");
                assert!(!self_test.enabled);
                assert_eq!(
                    self_test.disabled_reason.as_deref(),
                    Some(crate::sequence_access::DISABLED_REASON)
                );
                assert!(!allowed.pilot && !allowed.nitrogen && !allowed.nitrous);
                assert_eq!(
                    led_for(&state, &policy, "Pilot", 0),
                    LED_DISABLED_BRIGHTNESS
                );
                // A press is refused; it does not fall back to the Pilot valve.
                let gpio = crate::gpio::GpioPins::new_isolated();
                let (tx, mut rx) = mpsc::channel(4);
                install(&state, &gpio, &Arc::new(Mutex::new(allowed)), &tx);
                gpio.trigger_input_for_test(PILOT_VALVE_PIN, true);
                assert!(sent(&mut rx).is_empty());
            }
        }
    }

    /// A Nitrogen panel press that would open the supply during a seeded FC
    /// hold is ignored with the reason (the panel cannot confirm); one that
    /// closes it (open confirmed, or an open pending) is sent.
    #[tokio::test]
    async fn a_panel_supply_open_during_a_seeded_fc_hold_is_ignored() {
        crate::mode_suite!(Normal, Testing, Hitl);
        let state = crate::state::tests::test_app_state().await;
        *state.state.lock().unwrap() = FlightState::Idle;
        state.gse.lock().unwrap().engine.config.grouped_panel = false;
        set(&state, Some(PanelMode::Valves), None).unwrap();
        state
            .fc_phase
            .seed_hold_for_test(crate::gse::automatic_generation(&state));
        let gpio = crate::gpio::GpioPins::new_isolated();
        gpio.set_input_for_test(ALL_BUTTONS_ENABLE_PIN, true);
        let allowed = Arc::new(Mutex::new(AllowedActions {
            nitrogen: true,
            ..Default::default()
        }));
        let (tx, mut rx) = mpsc::channel(4);
        gpio.setup_input_pin(NITROGEN_TANK_VALVE_PIN).unwrap();
        setup_button_callback(
            state.clone(),
            gpio.clone(),
            allowed,
            tx,
            NITROGEN_TANK_VALVE_PIN,
            |a| a.nitrogen,
            TelemetryCommand::Nitrogen,
            Duration::from_millis(1),
        )
        .unwrap();
        let ignored = |state: &AppState| {
            state
                .notifications_snapshot()
                .iter()
                .filter(|n| n.message.contains("button press: confirmation required"))
                .count()
        };
        gpio.trigger_input_for_test(NITROGEN_TANK_VALVE_PIN, true);
        assert!(sent(&mut rx).is_empty());
        assert_eq!(ignored(&state), 1);
        // The pending open first: the GSE runtime has no valve report yet.
        for (key_state, label) in [(false, "pending open"), (true, "confirmed open")] {
            if key_state {
                state.set_umbilical_valve_state(9, true);
            } else {
                state.set_pending_umbilical_valve_state(9, true);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            gpio.trigger_input_for_test(NITROGEN_TANK_VALVE_PIN, true);
            assert_eq!(sent(&mut rx), ["Nitrogen"], "{label}: the close is sent");
            assert_eq!(ignored(&state), 1, "{label}");
        }
    }
}
