//! Building the action policy, software buttons, GPIO and the sequence loops.

use super::*;

pub(super) fn build_policy(
    state: &AppState,
    cfg: &SequenceConfig,
    runtime: &SequenceRuntime,
    inputs: PolicyInputs,
) -> ActionPolicyMsg {
    let test_fire_fill = crate::igt::test_fire_fill(state);
    if !inputs.key_enabled {
        let mut policy = policy_with_overrides(
            false,
            inputs.software_buttons_enabled,
            inputs.valves,
            HashMap::new(),
        );
        set_control_enabled(&mut policy, "Abort", true);
        return policy;
    }

    if inputs.flight_state == FlightState::Armed {
        let mut enabled = HashMap::new();
        if !vent_closed_for_launch(inputs.valves) {
            if let Some(blink) = command_prompt_blink(
                state,
                cfg,
                inputs.valves,
                "NormallyOpen",
                false,
                inputs.now_ms,
            ) {
                enabled.insert("NormallyOpen", blink);
            }
        } else if !state.launch_indicator_latched() {
            enabled.insert("Launch", BlinkMode::Slow);
            enabled.insert("GroundStationLaunch", BlinkMode::Slow);
        } else {
            enabled.insert("Launch", BlinkMode::None);
            enabled.insert("GroundStationLaunch", BlinkMode::None);
        }
        enabled.insert("Dump", BlinkMode::None);
        let mut policy = policy_with_overrides(
            true,
            inputs.software_buttons_enabled,
            inputs.valves,
            enabled,
        );
        enable_launch_when_key_pressed(&mut policy, inputs);
        return policy;
    }

    if !is_fill_state(inputs.flight_state) {
        // Idle/other non-fill states: keep controls available with no highlight.
        // RetractPlumbing is one-way: once actuated, keep it disabled.
        let mut enabled: HashMap<&'static str, BlinkMode> = HashMap::new();
        for cmd in all_command_names() {
            if cmd == "RetractPlumbing" && inputs.valves.retract == Some(true) {
                continue;
            }
            enabled.insert(cmd, BlinkMode::None);
        }
        // In Idle, make the first fill-transition action the only illuminated action.
        // All other controls remain available (dimmed client-side when not blinking).
        if !test_fire_fill
            && inputs.flight_state == FlightState::Idle
            && let Some(blink) = command_prompt_blink(
                state,
                cfg,
                inputs.valves,
                "NormallyOpen",
                true,
                inputs.now_ms,
            )
        {
            enabled.insert("NormallyOpen", blink);
        }
        if !test_fire_fill
            && inputs.flight_state == FlightState::Idle
            && let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", false, inputs.now_ms)
        {
            enabled.insert("Dump", blink);
        }
        let mut policy = policy_with_overrides(
            true,
            inputs.software_buttons_enabled,
            inputs.valves,
            enabled,
        );
        if !crate::runtime_mode::is_test_fire() && inputs.flight_state != FlightState::Idle {
            set_control_enabled(&mut policy, "Launch", false);
            set_control_enabled(&mut policy, "GroundStationLaunch", false);
        }
        enable_launch_when_key_pressed(&mut policy, inputs);
        return policy;
    }

    let mut recommended: HashMap<&'static str, BlinkMode> = HashMap::new();

    if sequence_expects_normally_open(runtime.step)
        && let Some(blink) = command_prompt_blink(
            state,
            cfg,
            inputs.valves,
            "NormallyOpen",
            true,
            inputs.now_ms,
        )
    {
        recommended.insert("NormallyOpen", blink);
    }
    if sequence_expects_normally_closed(runtime.step, test_fire_fill)
        && let Some(blink) = command_prompt_blink(
            state,
            cfg,
            inputs.valves,
            "NormallyOpen",
            false,
            inputs.now_ms,
        )
    {
        recommended.insert("NormallyOpen", blink);
    }

    match runtime.step {
        SequenceStep::SetupValves => {
            if !test_fire_fill
                && let Some(blink) = command_prompt_blink(
                    state,
                    cfg,
                    inputs.valves,
                    "NormallyOpen",
                    false,
                    inputs.now_ms,
                )
            {
                recommended.insert("NormallyOpen", blink);
            }
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", false, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::NitrogenFill => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrogen", true, inputs.now_ms)
            {
                recommended.insert("Nitrogen", blink);
            }
        }
        SequenceStep::CloseNitrogen => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrogen", false, inputs.now_ms)
            {
                recommended.insert("Nitrogen", blink);
            }
        }
        SequenceStep::NitrogenLeakCheck => {}
        SequenceStep::RecoverNitrogenClose => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrogen", false, inputs.now_ms)
            {
                recommended.insert("Nitrogen", blink);
            } else if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", true, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::RecoverNitrogenVent => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", true, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::RecoverNitrogenCloseDump => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", false, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::DumpNitrogen => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", true, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::CloseDump => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", false, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::AwaitFillTestDecision => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrogen", true, inputs.now_ms)
            {
                recommended.insert("Nitrogen", blink);
            }
        }
        SequenceStep::OpenNitrous => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrous", true, inputs.now_ms)
            {
                recommended.insert("Nitrous", blink);
            }
        }
        SequenceStep::CloseNitrous => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrous", false, inputs.now_ms)
            {
                recommended.insert("Nitrous", blink);
            }
        }
        SequenceStep::NitrousSoak => {}
        SequenceStep::RecoverNitrousClose => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Nitrous", false, inputs.now_ms)
            {
                recommended.insert("Nitrous", blink);
            } else if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", true, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::RecoverNitrousVent => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", true, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::RecoverNitrousCloseDump => {
            if let Some(blink) =
                command_prompt_blink(state, cfg, inputs.valves, "Dump", false, inputs.now_ms)
            {
                recommended.insert("Dump", blink);
            }
        }
        SequenceStep::CloseNormallyOpen => {
            if let Some(blink) = command_prompt_blink(
                state,
                cfg,
                inputs.valves,
                "NormallyOpen",
                false,
                inputs.now_ms,
            ) {
                recommended.insert("NormallyOpen", blink);
            }
        }
        SequenceStep::RetractFillLines => {
            if let Some(blink) = command_prompt_blink(
                state,
                cfg,
                inputs.valves,
                "RetractPlumbing",
                true,
                inputs.now_ms,
            ) {
                recommended.insert("RetractPlumbing", blink);
            }
        }
        SequenceStep::ArmedReady => {
            if !state.launch_indicator_latched() {
                recommended.insert("Launch", BlinkMode::Slow);
                recommended.insert("GroundStationLaunch", BlinkMode::Slow);
            }
        }
    }

    let mut policy = policy_with_overrides(
        true,
        inputs.software_buttons_enabled,
        inputs.valves,
        recommended,
    );
    set_control_enabled(&mut policy, "Launch", false);
    set_control_enabled(&mut policy, "GroundStationLaunch", false);
    enable_launch_when_key_pressed(&mut policy, inputs);
    policy
}
pub(super) fn read_key_enabled(state: &AppState, cfg: &SequenceConfig) -> bool {
    if crate::flight_sim::sim_mode_enabled() {
        return true;
    }
    if crate::runtime_mode::is_testing() {
        return true;
    }
    if cfg!(feature = "raspberry_pi")
        || crate::runtime_mode::is_hitl()
        || crate::runtime_mode::is_test_fire()
    {
        return true;
    }
    if !cfg.key_required {
        return true;
    }
    state
        .gpio
        .read_input_pin(cfg.key_enable_pin)
        .unwrap_or(false)
}
pub(super) fn read_software_buttons_enabled(state: &AppState, cfg: &SequenceConfig) -> bool {
    if crate::flight_sim::sim_mode_enabled() {
        return true;
    }
    if crate::runtime_mode::is_testing() {
        return true;
    }
    if crate::runtime_mode::is_hitl() || crate::runtime_mode::is_test_fire() {
        return true;
    }
    if cfg!(feature = "raspberry_pi") {
        return state
            .gpio
            .read_input_pin(crate::gpio_panel::ALL_BUTTONS_ENABLE_PIN)
            .unwrap_or(false);
    }
    state
        .gpio
        .read_input_pin(cfg.software_disable_pin)
        .map(|is_high| !is_high)
        .unwrap_or(true)
}
/// Why one mode's sequence loop ended.
pub(super) enum SequenceExit {
    Shutdown,
    ModeChanged,
}
/// GPIO inputs the sequence reads, set up once each (setting a pin up again
/// would reset the simulated input).
#[derive(Default)]
pub(super) struct SequenceGpio {
    pub(super) key: bool,
    pub(super) software_disable: bool,
}
pub(super) fn setup_sequence_gpio(state: &AppState, cfg: &SequenceConfig, done: &mut SequenceGpio) {
    if !done.key
        && cfg.key_required
        && !crate::runtime_mode::is_hitl()
        && !crate::runtime_mode::is_test_fire()
    {
        done.key = true;
        if let Err(err) = state.gpio.setup_input_pin(cfg.key_enable_pin) {
            eprintln!(
                "Sequence key GPIO setup failed (pin {}): {}",
                cfg.key_enable_pin, err
            );
        }
    }

    if !done.software_disable
        && !crate::runtime_mode::is_testing()
        && !cfg!(feature = "raspberry_pi")
        && !crate::runtime_mode::is_hitl()
        && !crate::runtime_mode::is_test_fire()
    {
        done.software_disable = true;
        if let Err(err) = state.gpio.setup_input_pin(cfg.software_disable_pin) {
            eprintln!(
                "Software disable GPIO setup failed (pin {}): {}",
                cfg.software_disable_pin, err
            );
        }
    }
}
/// Runs the GSE sequence for the station's lifetime. Each station mode runs
/// the loop its old build ran (HITL: manual policy only; otherwise the
/// automatic sequence). A mode switch ends the loop and starts the new mode's
/// loop with fresh local state, as a restarted process would.
pub fn start_sequence_task(
    state: Arc<AppState>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    // RUNTIME-MODE-BOOT: gse::initialize restores qualification state for the
    // boot mode; the station mode switch re-runs the mode-dependent part.
    crate::gse::initialize(&state);
    let cfg = SequenceConfig::from_env();
    let mut gpio = SequenceGpio::default();
    setup_sequence_gpio(&state, &cfg, &mut gpio);

    tokio::spawn(async move {
        let mut modes = crate::runtime_mode::subscribe();
        loop {
            let token = crate::runtime_mode::token();
            modes.borrow_and_update();
            let exit = if token.mode == crate::station_mode::Mode::Hitl {
                hitl_sequence_loop(&state, &mut shutdown_rx, token).await
            } else {
                setup_sequence_gpio(&state, &cfg, &mut gpio);
                sequence_loop(&state, &cfg, &mut shutdown_rx, token).await
            };
            match exit {
                SequenceExit::Shutdown => break,
                SequenceExit::ModeChanged => continue,
            }
        }
    })
}
pub(super) async fn hitl_sequence_loop(
    state: &Arc<AppState>,
    shutdown_rx: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
) -> SequenceExit {
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if !token.is_current() {
                    return SequenceExit::ModeChanged;
                }
                #[cfg(test)]
                if crate::runtime_mode::is_test_fire() {
                    crate::recovery_pending_probe::sequence_tick(state);
                }
                state.expire_pending_umbilical_valve_states(UMBILICAL_PENDING_VALVE_TIMEOUT);
                crate::gse::tick(state, state.hitl_button_interlock_satisfied());
                let valves = ValveSnapshot::read(state);
                let _admission = crate::runtime_mode::admission();
                if !token.is_current() {
                    return SequenceExit::ModeChanged;
                }
                state.set_action_policy(hitl_action_policy(valves));
            }
            recv = shutdown_rx.recv() => {
                match recv {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) | Err(broadcast::error::RecvError::Closed) => return SequenceExit::Shutdown,
                }
            }
        }
    }
}
pub(super) async fn sequence_loop(
    state: &Arc<AppState>,
    cfg: &SequenceConfig,
    shutdown_rx: &mut broadcast::Receiver<()>,
    token: crate::runtime_mode::ModeToken,
) -> SequenceExit {
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut runtime = SequenceRuntime::default();
    let mut last_flight_state: Option<FlightState> = None;

    loop {
        tokio::select! {
            _ = tick.tick() => {}
            recv = shutdown_rx.recv() => {
                match recv {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) | Err(broadcast::error::RecvError::Closed) => return SequenceExit::Shutdown,
                }
            }
        }
        if !token.is_current() {
            return SequenceExit::ModeChanged;
        }

        // Acquire before observations/GSE waits. Recovery cannot advance
        // the epoch while this tick can still publish managed state.
        let Some(sequence_observation) =
            begin_sequence_tick(state, &mut runtime, &mut last_flight_state)
        else {
            continue;
        };
        #[cfg(test)]
        if crate::runtime_mode::is_test_fire() {
            crate::recovery_pending_probe::sequence_tick(state);
        }
        let generation = runtime.generation;
        state.expire_pending_umbilical_valve_states(UMBILICAL_PENDING_VALVE_TIMEOUT);
        let mut flight_state = *state.state.lock().unwrap();
        #[cfg(all(test, not(feature = "firmware_sim")))]
        if !crate::runtime_mode::is_hitl_or_test_fire() {
            crate::normal_publication_probe::point(
                state,
                crate::normal_publication_probe::Site::CountedTick,
                flight_state as u8,
            )
            .await;
        }
        let valves = ValveSnapshot::read(state);
        let pressure_psi = *state.latest_ox_tank_pressure.lock().unwrap();
        let current_mass_kg = *state.latest_fill_mass_kg.lock().unwrap();
        let now = Instant::now();
        let now_ms = crate::telemetry_task::get_current_timestamp_ms();
        let key_enabled = read_key_enabled(state, &cfg);
        let software_buttons_enabled = read_software_buttons_enabled(state, &cfg);
        let sequence_active = !crate::runtime_mode::is_test_fire()
            || !matches!(flight_state, FlightState::Startup | FlightState::Idle);

        if crate::runtime_mode::is_test_fire() {
            // Readiness is published only by the original dequeued event
            // owner. The live policy timer must not manufacture intent.
            if flight_state == FlightState::Idle {
                runtime = SequenceRuntime::for_generation(generation);
                sequence_observation.update_policy(state, flight_state, runtime.policy_state());
            } else if last_flight_state != Some(FlightState::PreFill)
                && flight_state == FlightState::PreFill
            {
                runtime = SequenceRuntime::for_generation(generation);
                sequence_observation.update_policy(state, flight_state, runtime.policy_state());
                state.add_temporary_notification(
                    "Test-fire sequence started. Use the sequencing LEDs to move valves into the required starting positions.",
                );
            }
        }

        crate::gse::tick(state, key_enabled && software_buttons_enabled);
        if sequence_active && !crate::gse::claimed(state) {
            update_sequence_runtime(
                &state,
                &mut runtime,
                &cfg,
                valves,
                pressure_psi,
                current_mass_kg,
                now,
            );
        }
        if !crate::gse::claimed(state) {
            flight_state = drive_observed_prelaunch_state(
                state,
                &runtime,
                valves,
                flight_state,
                sequence_observation.captured(),
            );
        }
        sequence_observation.update_policy(state, flight_state, runtime.policy_state());
        let policy = build_policy(
            &state,
            &cfg,
            &runtime,
            PolicyInputs {
                flight_state,
                key_enabled,
                software_buttons_enabled,
                valves,
                now_ms,
            },
        );
        {
            // A switch re-derives the policy for the new mode; never
            // overwrite it with this tick's old-mode policy.
            let _admission = crate::runtime_mode::admission();
            if !token.is_current() {
                return SequenceExit::ModeChanged;
            }
            state.set_action_policy(policy);
        }
        last_flight_state = Some(flight_state);
    }
}
pub fn refresh_action_policy_now(state: &Arc<AppState>) {
    let Some(observation) = crate::automatic_flight_state::Observation::begin(state) else {
        return;
    };
    refresh_action_policy_at_generation(state, observation.generation(), Some(&observation));
}
/// Only GSE's existing serialized command owner calls this entry point.
/// Its dispatch gate already excludes reset epoch changes; reacquiring that
/// non-reentrant gate here would deadlock the command owner.
pub(crate) fn refresh_action_policy_under_dispatch(_state: &Arc<AppState>) {
    // The actual public command wrapper carries the original observation and
    // refreshes after dropping Dispatch. No config/provider/publisher reentry.
}
pub(crate) fn refresh_action_policy_with_observation(
    state: &Arc<AppState>,
    observation: &crate::automatic_flight_state::Observation,
) {
    refresh_action_policy_at_generation(state, observation.generation(), Some(observation));
}
pub(crate) fn refresh_action_policy_projection(state: &Arc<AppState>) {
    // This is UI projection only; it cannot select/admit another phase.
    refresh_action_policy_at_generation(state, crate::gse::automatic_generation(state), None);
}
pub(super) fn refresh_action_policy_at_generation(
    state: &Arc<AppState>,
    generation: u64,
    observation: Option<&crate::automatic_flight_state::Observation>,
) {
    let cfg = SequenceConfig::from_env();
    if crate::runtime_mode::is_hitl() {
        let valves = ValveSnapshot::read(state);
        state.set_action_policy(hitl_action_policy(valves));
        return;
    }

    let mut runtime = SequenceRuntime::from_policy_state(state.sequence_policy_state_snapshot());
    runtime.bind_generation(generation);
    let mut flight_state = *state.state.lock().unwrap();
    let valves = ValveSnapshot::read(state);
    let now_ms = crate::telemetry_task::get_current_timestamp_ms();
    let key_enabled = read_key_enabled(state, &cfg);
    let software_buttons_enabled = read_software_buttons_enabled(state, &cfg);

    // TF readiness state is owned solely by a fresh dequeued packet's original
    // generation/Stop/SDK admission. Policy refresh never mints that authority.
    if !crate::gse::claimed(state)
        && let Some(observation) = observation
    {
        flight_state = drive_observed_prelaunch_state(
            state,
            &runtime,
            valves,
            flight_state,
            observation.captured(),
        );
    }
    if let Some(observation) = observation {
        observation.update_policy(state, flight_state, runtime.policy_state());
    }
    let policy = build_policy(
        state,
        &cfg,
        &runtime,
        PolicyInputs {
            flight_state,
            key_enabled,
            software_buttons_enabled,
            valves,
            now_ms,
        },
    );
    state.set_action_policy(policy);
}
