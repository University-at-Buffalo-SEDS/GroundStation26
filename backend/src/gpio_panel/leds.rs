//! Button callbacks, LED/alarm output tasks and output helpers.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn setup_button_callback<F>(
    state: Arc<AppState>,
    gpio: Arc<crate::gpio::GpioPins>,
    allowed: Arc<Mutex<AllowedActions>>,
    tx: mpsc::Sender<TelemetryCommand>,
    pin: u8,
    can_press: F,
    cmd: TelemetryCommand,
    debounce: Duration,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(&AllowedActions) -> bool + Send + Sync + 'static,
{
    static LAST_WARN_MS_BY_CMD: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    static WARN_INTERVAL_MS: AtomicU64 = AtomicU64::new(3_000);
    let _gpio_for_callback = gpio.clone();
    let can_press = Arc::new(can_press);

    gpio.setup_callback_input_pin(pin, Trigger::RisingEdge, debounce, move |is_high| {
        let _=state.control_ingress.run_sync(|| {
        if !is_high {
            return;
        }
        let fill_captured = matches!(cmd, TelemetryCommand::Nitrous | TelemetryCommand::StartFill)
            .then(|| crate::fill_recording::Captured::capture(&state));
        let generation = if matches!(cmd, TelemetryCommand::Abort) {
            0
        } else {
            crate::gse::capture_operator_origin(&state).unwrap_or(0)
        };
        let launch_revision = crate::board_abort::capture_launch_revision(&state, &cmd);
        let plumbing_origin = crate::actuator_plumbing::capture_motion_origin(&state, &cmd);
        if crate::runtime_mode::is_hitl()
            && state.hitl_button_interlock_enabled()
            && !is_input_enabled(&_gpio_for_callback, ALL_BUTTONS_ENABLE_PIN)
        {
            let now_ms = crate::telemetry_task::get_current_timestamp_ms();
            let warn_map = LAST_WARN_MS_BY_CMD.get_or_init(|| Mutex::new(HashMap::new()));
            let mut guard = warn_map.lock().unwrap();
            let cmd_name = format!("{cmd:?}");
            let last = guard.get(&cmd_name).copied().unwrap_or(0);
            if now_ms.saturating_sub(last) >= WARN_INTERVAL_MS.load(Ordering::Relaxed) {
                guard.insert(cmd_name.clone(), now_ms);
                drop(guard);
                emit_notification_warning(
                    &state,
                    format!("Ignored {cmd_name} button press: button interlock is enabled"),
                );
            }
            return;
        }
        if !can_press(&allowed.lock().unwrap()) {
            let policy = state.action_policy_snapshot();
            // A sequence switched off by "Launch sequence only" is refused
            // with that setting's reason; the button never falls back to
            // its valve.
            let panel_cmd = crate::gse::panel_name(&state, crate::sequences::command_name(&cmd));
            let launch_only_reason = policy
                .controls
                .iter()
                .find(|c| c.cmd == panel_cmd)
                .and_then(|c| c.disabled_reason.as_deref())
                // The proximity lock names who is in range; say it on a press too.
                .filter(|reason| *reason == crate::sequence_access::DISABLED_REASON || reason.starts_with("Proximity lock"))
                .map(str::to_owned);
            if let Some(reason) = launch_only_reason {
                let now_ms = crate::telemetry_task::get_current_timestamp_ms();
                let warn_map = LAST_WARN_MS_BY_CMD.get_or_init(|| Mutex::new(HashMap::new()));
                let mut guard = warn_map.lock().unwrap();
                let last = guard.get(&panel_cmd).copied().unwrap_or(0);
                if now_ms.saturating_sub(last) >= WARN_INTERVAL_MS.load(Ordering::Relaxed) {
                    guard.insert(panel_cmd.clone(), now_ms);
                    drop(guard);
                    emit_notification_warning(
                        &state,
                        format!("Ignored {panel_cmd} button press: {reason}"),
                    );
                }
            } else if !policy.key_enabled {
                let now_ms = crate::telemetry_task::get_current_timestamp_ms();
                let warn_map = LAST_WARN_MS_BY_CMD.get_or_init(|| Mutex::new(HashMap::new()));
                let mut guard = warn_map.lock().unwrap();
                let cmd_name = format!("{cmd:?}");
                let last = guard.get(&cmd_name).copied().unwrap_or(0);
                if now_ms.saturating_sub(last) >= WARN_INTERVAL_MS.load(Ordering::Relaxed) {
                    guard.insert(cmd_name.clone(), now_ms);
                    drop(guard);
                    emit_notification_warning(
                        &state,
                        format!(
                            "Ignored {cmd_name} button press: safety key is not installed/enabled"
                        ),
                    );
                }
            }
            return;
        }
        let command = crate::gse::panel_command(&state, cmd.clone());
        // A supply open during a seeded FC hold needs the operator's
        // confirmation, which the panel cannot give: the app asks for it.
        if let Some(reason) = crate::gse::overpressure::supply_open_refusal(&state, &command, None) {
            emit_notification_warning(
                &state,
                format!("Ignored {:?} button press: {reason}", command),
            );
            return;
        }
        // The zero warning before a fill needs the operator's Continue, which
        // the panel cannot give either.
        if let Some(reason) = crate::gse::fill_zero::start_refusal(&state, &command, None) {
            emit_notification_warning(&state, format!("Ignored StartFill button press: {reason}"));
            return;
        }
        let command = if matches!(command, TelemetryCommand::StartFill) {
            let Some(captured) = fill_captured else { return; };
            let weak = Arc::downgrade(&state);
            let allowed = allowed.clone(); let predicate = can_press.clone(); let gpio = _gpio_for_callback.clone();
            let original_name = crate::sequences::command_name(&cmd);
            let authority = crate::fill_recording::Authority::Physical { current: Arc::new(move || {
                let Some(state) = weak.upgrade() else { return false; };
                if state.control_ingress.is_closed() || crate::gse::panel_name(&state, original_name) != "StartFill" { return false; }
                if crate::runtime_mode::is_hitl() && state.hitl_button_interlock_enabled() && !is_input_enabled(&gpio, ALL_BUTTONS_ENABLE_PIN) { return false; }
                predicate(&allowed.lock().unwrap())
            }) };
            TelemetryCommand::FillWithRecording { origin: captured.bind(authority, None) }
        } else { command };
        if queue_gpio_command(
            &tx,
            generation,
            plumbing_origin,
            launch_revision,
            command,
        )
        .is_err()
        {
            eprintln!("GPIO button pin {pin}: failed to send command");
        }

        });
    })?;
    Ok(())
}
pub(super) fn spawn_gpio_led_thread(state: Arc<AppState>, allowed: Arc<Mutex<AllowedActions>>) {
    let mut shutdown_rx = state.shutdown_subscribe();
    thread::spawn(move || {
        gpio_led_task(state, allowed, &mut shutdown_rx);
    });
}
pub(super) fn gpio_led_task(
    state: Arc<AppState>,
    allowed: Arc<Mutex<AllowedActions>>,
    shutdown_rx: &mut tokio::sync::broadcast::Receiver<()>,
) {
    let mut last_levels: HashMap<u8, u8> = HashMap::new();
    loop {
        match shutdown_rx.try_recv() {
            Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            | Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
        }
        let frame_started = Instant::now();
        let now_ms = crate::telemetry_task::get_current_timestamp_ms();

        let policy = state.action_policy_snapshot();
        let actions = allowed_from_policy(&state, &policy);

        {
            let mut slot = allowed.lock().unwrap();
            *slot = actions;
        }

        let gpio = &state.gpio;
        set_led(
            gpio,
            &mut last_levels,
            IGNITER_PIN_LED,
            led_for(&state, &policy, "Igniter", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            ABORT_PIN_LED,
            led_for(&state, &policy, "Abort", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            LAUNCH_PIN_LED,
            led_for(&state, &policy, "Launch", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            DUMP_PIN_LED,
            led_for(&state, &policy, "Dump", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            NORMALLY_OPEN_LED,
            led_for(&state, &policy, "NormallyOpen", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            PILOT_VALVE_LED,
            led_for(&state, &policy, "Pilot", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            NITROGEN_TANK_VALVE_LED,
            led_for(&state, &policy, "Nitrogen", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            NITROUS_TANK_VALVE_LED,
            led_for(&state, &policy, "Nitrous", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            RETRACT_PIN_LED,
            led_for(&state, &policy, "RetractPlumbing", now_ms),
        );
        set_led(
            gpio,
            &mut last_levels,
            MASTER_ALARM_LED,
            master_alarm_led_for(&state, now_ms),
        );
        set_binary_output(
            gpio,
            &mut last_levels,
            MASTER_ALARM_BUZZER,
            master_alarm_buzzer_for(&state, now_ms),
        );

        let frame_budget = Duration::from_millis(LED_FRAME_MS);
        let elapsed = frame_started.elapsed();
        if elapsed < frame_budget {
            thread::sleep(frame_budget - elapsed);
        }
    }
}
pub(super) fn allowed_from_policy(state: &AppState, policy: &ActionPolicyMsg) -> AllowedActions {
    let enabled = |cmd: &str| {
        let cmd = crate::gse::panel_name(state, cmd);
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .map(|c| c.enabled)
            .unwrap_or(false)
    };

    AllowedActions {
        launch: enabled("Launch"),
        dump: enabled("Dump"),
        igniter: enabled("Igniter"),
        normally_open: enabled("NormallyOpen"),
        pilot: enabled("Pilot"),
        nitrogen: enabled("Nitrogen"),
        nitrous: enabled("Nitrous"),
        fill_lines: enabled("RetractPlumbing"),
    }
}
/// Read-only mirror of the same mapping and LED calculation used by the panel.
/// Brightness describes the requested output, not electrical lamp feedback.
pub(crate) fn panel_indicators(state: &AppState) -> serde_json::Value {
    let policy = state.action_policy_snapshot();
    let now = crate::telemetry_task::get_current_timestamp_ms();
    let rows: Vec<_> = [
        ("Pilot", "Pilot"),
        ("Vent", "NormallyOpen"),
        ("Dump", "Dump"),
        ("Nitrogen", "Nitrogen"),
        ("Nitrous", "Nitrous"),
        ("QD", "RetractPlumbing"),
        ("Launch", "Launch"),
        ("Igniter", "Igniter"),
        ("Abort", "Abort"),
    ]
    .into_iter()
    .map(|(physical, original)| {
        let command = crate::gse::panel_name(state, original);
        let control = policy.controls.iter().find(|c| c.cmd == command);
        let label = match command.as_str() {
            "ValveSelfTest" => "Valve test",
            "NitrogenTest" => "Nitrogen test",
            "StartFill" => "Start fill",
            "PauseFill" => "Pause fill",
            "CancelFill" => "Cancel fill",
            "RetractPlumbing" => "QD retract",
            _ => physical,
        };
        serde_json::json!({"physical":physical,"action":label,"command":command,
            "enabled":control.is_some_and(|c|c.enabled),
            "actuated":control.and_then(|c|c.actuated),
            "blink":control.map(|c|&c.blink),
            "brightness":led_for(state,&policy,original,now)})
    })
    .collect();
    serde_json::json!({"key_enabled":policy.key_enabled,
        "software_buttons_enabled":policy.software_buttons_enabled,"controls":rows})
}
pub(super) fn led_for(state: &AppState, policy: &ActionPolicyMsg, cmd: &str, now_ms: u64) -> f64 {
    let mapped = crate::gse::panel_name(state, cmd);
    let cmd = mapped.as_str();
    if cmd == "Launch" && state.launch_indicator_latched() {
        return 1.0;
    }
    if cmd == "Abort" && state.abort_indicator_latched() {
        return 1.0;
    }
    let Some(control) = policy.controls.iter().find(|c| c.cmd == cmd) else {
        return LED_DISABLED_BRIGHTNESS;
    };
    if crate::runtime_mode::is_hitl()
        && cmd == "Launch"
        && control.enabled
        && (state.hitl_button_interlock_enabled() || state.hitl_launch_interlock_enabled())
        && state.hitl_button_interlock_satisfied()
        && state.hitl_launch_interlock_satisfied()
    {
        return 1.0;
    }
    // A running QD retraction blinks its LED whether or not the control can
    // be pressed again.
    if control.progress.as_ref().is_some_and(|p| {
        matches!(
            p.state,
            crate::sequences::ControlProgressState::Starting
                | crate::sequences::ControlProgressState::Running
        )
    }) {
        return blink_brightness(BlinkMode::Fast, Some(false), now_ms);
    }
    if !control.enabled {
        return LED_DISABLED_BRIGHTNESS;
    }
    let recommended = !matches!(control.blink, BlinkMode::None);
    if recommended {
        blink_brightness(control.blink.clone(), control.actuated, now_ms)
    } else if control.actuated.unwrap_or(false) {
        1.0
    } else {
        LED_DISABLED_BRIGHTNESS
    }
}
pub(super) fn current_unacked_alarm_severity(state: &AppState) -> Option<AlarmSeverity> {
    let ack = state.alert_ack_state_snapshot();
    let mut has_warning = false;
    let mut has_error = false;

    for alert in state.recent_alerts_snapshot() {
        match alert.severity.as_str() {
            "warning" if alert.timestamp_ms > ack.warning_ack_timestamp_ms => {
                has_warning = true;
            }
            "error" if alert.timestamp_ms > ack.error_ack_timestamp_ms => {
                has_error = true;
            }
            _ => {}
        }
    }

    if has_error {
        Some(AlarmSeverity::Error)
    } else if has_warning {
        Some(AlarmSeverity::Warning)
    } else {
        None
    }
}
pub(super) fn master_alarm_led_for(state: &AppState, now_ms: u64) -> f64 {
    let Some(severity) = current_unacked_alarm_severity(state) else {
        return 0.0;
    };
    alarm_led_brightness(severity, now_ms)
}
pub(super) fn master_alarm_buzzer_for(state: &AppState, now_ms: u64) -> bool {
    let Some(severity) = current_unacked_alarm_severity(state) else {
        return false;
    };
    alarm_active_window(severity, now_ms)
}
pub(super) fn alarm_active_window(severity: AlarmSeverity, now_ms: u64) -> bool {
    let (cycle_ms, on_ms) = match severity {
        AlarmSeverity::Error => (8_000_u64, 5_000_u64),
        AlarmSeverity::Warning => (3_500_u64, 500_u64),
    };
    now_ms % cycle_ms < on_ms
}
pub(super) fn alarm_led_brightness(severity: AlarmSeverity, now_ms: u64) -> f64 {
    match severity {
        AlarmSeverity::Warning => {
            let period_ms = 3_000_u64;
            let phase = (now_ms % period_ms) as f64 / period_ms as f64;
            0.5 - 0.5 * (std::f64::consts::TAU * phase).cos()
        }
        AlarmSeverity::Error => {
            let cycle_ms = 900_u64;
            let phase_ms = now_ms % cycle_ms;
            for offset_ms in [0_u64, 180, 360] {
                if let Some(pulse) = error_blink_pulse(phase_ms, offset_ms) {
                    return pulse;
                }
            }
            0.0
        }
    }
}
pub(super) fn error_blink_pulse(phase_ms: u64, offset_ms: u64) -> Option<f64> {
    let rise_ms = 35_u64;
    let hold_ms = 100_u64;
    let fall_ms = 35_u64;
    let pulse_ms = rise_ms + hold_ms + fall_ms;
    if phase_ms < offset_ms || phase_ms >= offset_ms + pulse_ms {
        return None;
    }
    let local_ms = phase_ms - offset_ms;
    if local_ms < rise_ms {
        Some(local_ms as f64 / rise_ms as f64)
    } else if local_ms < rise_ms + hold_ms {
        Some(1.0)
    } else {
        let fade_ms = local_ms - rise_ms - hold_ms;
        Some(1.0 - (fade_ms as f64 / fall_ms as f64))
    }
}
pub(super) fn is_input_enabled(gpio: &crate::gpio::GpioPins, pin: u8) -> bool {
    #[cfg(feature = "raspberry_pi")]
    {
        gpio.read_input_pin(pin).unwrap_or(false)
    }

    #[cfg(not(feature = "raspberry_pi"))]
    {
        let _ = (gpio, pin);
        true
    }
}
pub(super) fn blink_brightness(blink: BlinkMode, actuated: Option<bool>, now_ms: u64) -> f64 {
    let (period_ms, dim, bright, invert) = match (blink, actuated.unwrap_or(false)) {
        (BlinkMode::None, _) => return 1.0,
        (BlinkMode::Slow, false) => (1_800_u64, 0.16, 0.82, false),
        (BlinkMode::Slow, true) => (1_800_u64, 0.2, 0.82, true),
        (BlinkMode::Fast, false) => (600_u64, 0.12, 0.82, false),
        (BlinkMode::Fast, true) => (600_u64, 0.16, 0.82, true),
    };
    let phase = (now_ms % period_ms) as f64 / period_ms as f64;
    let wave = 0.5 - 0.5 * (std::f64::consts::TAU * phase).cos();
    let pulse = if invert { 1.0 - wave } else { wave };
    dim + (bright - dim) * pulse
}
pub(super) fn set_led(
    gpio: &crate::gpio::GpioPins,
    last_levels: &mut HashMap<u8, u8>,
    pin: u8,
    brightness: f64,
) {
    let quantized = (brightness.clamp(0.0, 1.0) * 255.0).round() as u8;
    if last_levels.get(&pin).copied() == Some(quantized) {
        return;
    }
    last_levels.insert(pin, quantized);
    if let Err(e) = gpio.write_led_brightness(pin, f64::from(quantized) / 255.0) {
        eprintln!("GPIO LED pin {pin} PWM write failed: {e}");
    }
}
pub(super) fn set_binary_output(
    gpio: &crate::gpio::GpioPins,
    last_levels: &mut HashMap<u8, u8>,
    pin: u8,
    enabled: bool,
) {
    let next = if enabled { 255 } else { 0 };
    if last_levels.get(&pin).copied() == Some(next) {
        return;
    }
    last_levels.insert(pin, next);
    if let Err(e) = gpio.write_output_pin(pin, enabled) {
        eprintln!("GPIO output pin {pin} write failed: {e}");
    }
}
