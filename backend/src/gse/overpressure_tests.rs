//! Tank overpressure protection: thresholds, sustained time, implausible
//! sensor steps, 950 psi ordering,
//! latch/acknowledgement and no interference from T0 onward. Runs in every
//! build (default, hitl_mode, test_fire_mode).
use super::tests::{button_test_state, pump_test_link};
use super::*;

const NITROUS_CLOSE: (&str, u8) = ("ACTUATOR_COMMAND", 13);
const NITROGEN_CLOSE: (&str, u8) = ("ACTUATOR_COMMAND", 12);
const DUMP_OPEN: (&str, u8) = ("VALVE_COMMAND", 2);
const VENT_OPEN: (&str, u8) = ("VALVE_COMMAND", 1);
const PILOT_OPEN: (&str, u8) = ("VALVE_COMMAND", 0);
const PILOT_CLOSE: (&str, u8) = ("VALVE_COMMAND", 3);
const AB_ABORT: (&str, u8) = ("ACTUATOR_COMMAND", 16);

struct Fixture {
    state: Arc<AppState>,
    sent: super::tests::TestCommands,
    peer: Arc<sedsnet::router::Router>,
    now: u64,
}
impl Fixture {
    /// Mid-session: a fill already climbed through the trust floor, so the
    /// threshold, debounce and latch cases exercise trusted readings.
    async fn new() -> Self {
        let f = Self::boot().await;
        f.state
            .gse
            .lock()
            .unwrap()
            .overpressure
            .lock()
            .trust_for_test();
        f
    }
    /// Station start: the first reading is untrusted.
    async fn boot() -> Self {
        let (state, sent, peer) = button_test_state().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(10_000);
            for key in KEYS {
                rt.observe_valve(key, false);
            }
        }
        Self {
            state,
            sent,
            peer,
            now: 10_000,
        }
    }
    /// One new valve-board sample, received and evaluated as on ingress.
    fn sample(&mut self, psi: f32) {
        self.now += 20;
        {
            let mut rt = self.state.gse.lock().unwrap();
            rt.test_now_ms = Some(self.now);
            rt.valve_pressure = Some(Sample {
                value: psi,
                at_ms: self.now,
            });
        }
        overpressure::evaluate(&self.state);
        pump_test_link(&self.state, &self.peer);
    }
    /// 13 samples at 50 Hz span 240 ms, one short of the 250 ms sustained
    /// time: the next sample at or above the threshold is the first that trips.
    fn lead(&mut self, psi: f32) {
        for _ in 0..13 {
            self.sample(psi);
        }
    }
    fn advance(&mut self, ms: u64) {
        self.now += ms;
        self.state.gse.lock().unwrap().test_now_ms = Some(self.now);
        overpressure::evaluate(&self.state);
        pump_test_link(&self.state, &self.peer);
    }
    fn commands(&self) -> Vec<(String, u8)> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(kind, bytes)| (kind.clone(), bytes[0] & 0x7f))
            .collect()
    }
    fn has(&self, command: (&str, u8)) -> bool {
        self.commands()
            .iter()
            .any(|(k, c)| k == command.0 && *c == command.1)
    }
    fn position(&self, command: (&str, u8)) -> Option<usize> {
        self.commands()
            .iter()
            .position(|(k, c)| k == command.0 && *c == command.1)
    }
    fn latch(&self) -> Option<overpressure::Latch> {
        self.state
            .gse
            .lock()
            .unwrap()
            .overpressure
            .lock()
            .latch
            .clone()
    }
}

fn assert_relief_order(f: &Fixture) {
    let order: Vec<_> = [NITROUS_CLOSE, NITROGEN_CLOSE, DUMP_OPEN, VENT_OPEN]
        .into_iter()
        .map(|c| {
            f.position(c)
                .unwrap_or_else(|| panic!("missing {c:?}: {:?}", f.commands()))
        })
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{:?}", f.commands());
}

#[tokio::test]
async fn relief_threshold_closes_supplies_opens_relief_and_latches_in_every_state() {
    for setup in 0..5 {
        let mut f = Fixture::new().await;
        {
            let mut rt = f.state.gse.lock().unwrap();
            match setup {
                0 => {} // idle
                1 => rt.manual_control = true,
                2 => rt.engine.status.phase = Phase::Paused,
                3 => {
                    rt.engine.status.phase = Phase::Filling;
                    rt.ground_station_control = false; // manual fill control
                }
                _ => {
                    let input = rt.input(true, true);
                    let _ = rt.engine.pause_for_failure(input.now_ms, "stale data");
                }
            }
        }
        f.sample(849.0);
        f.lead(849.9);
        f.sample(849.9);
        assert!(
            f.latch().is_none() && f.commands().is_empty(),
            "setup {setup}"
        );
        f.lead(851.0);
        assert!(
            f.latch().is_none() && f.commands().is_empty(),
            "setup {setup}: 240 ms"
        );
        f.sample(860.0);
        assert_relief_order(&f);
        assert!(!f.has(PILOT_OPEN), "no main valve below the abort pressure");
        let latch = f.latch().expect("latched");
        assert_eq!(latch.message, "Tank overpressure: 860 psi > 850");
        assert!(latch.relief_commanded);
        let rt = f.state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::Fault, "setup {setup}");
        assert!(rt.fill_trim.is_none() && rt.turbocharge.is_none());
        drop(rt);
        assert!(!f.state.abort_indicator_latched());
        assert_eq!(
            command_allowed(&f.state, &TelemetryCommand::Launch),
            Some(false)
        );
    }
}

#[tokio::test]
async fn single_spikes_stale_and_repeated_samples_never_trip() {
    let mut f = Fixture::new().await;
    for _ in 0..5 {
        f.sample(990.0);
        f.sample(100.0);
    }
    // The same capture evaluated repeatedly counts once.
    f.sample(990.0);
    for _ in 0..5 {
        overpressure::evaluate(&f.state);
    }
    f.sample(100.0);
    // Stale samples neither trip nor count.
    for _ in 0..3 {
        f.now += 20;
        let mut rt = f.state.gse.lock().unwrap();
        rt.test_now_ms = Some(f.now);
        rt.valve_pressure = Some(Sample {
            value: 990.0,
            at_ms: f.now - 2_500 + f.now % 7,
        });
        drop(rt);
        overpressure::evaluate(&f.state);
    }
    // Calibrated IADC never substitutes for the valve-board lane.
    f.state.gse.lock().unwrap().observe_pressure(Some(2000.0));
    overpressure::evaluate(&f.state);
    pump_test_link(&f.state, &f.peer);
    assert!(f.latch().is_none());
    assert!(f.commands().is_empty(), "{:?}", f.commands());
}

#[tokio::test]
async fn abort_threshold_opens_main_valve_for_the_window_then_closes_it_before_abort() {
    let mut f = Fixture::new().await;
    f.lead(960.0);
    assert!(f.commands().is_empty());
    f.sample(965.0);
    assert_relief_order(&f);
    let pilot_open = f.position(PILOT_OPEN).expect("main valve opened");
    assert!(
        pilot_open > f.position(VENT_OPEN).unwrap(),
        "relief first, then main valve"
    );
    assert!(!f.state.abort_indicator_latched());
    // Inside the window: no close, no Abort, nothing else commanded.
    let before = f.commands().len();
    f.advance(2_999);
    assert!(!f.has(PILOT_CLOSE));
    assert!(
        !f.state.abort_indicator_latched(),
        "Abort must not cut the 3 s window short"
    );
    assert_eq!(f.commands().len(), before);
    // The ordinary tick cannot re-close anything while the latch owns valves.
    tick(&f.state, true);
    pump_test_link(&f.state, &f.peer);
    assert!(!f.has(PILOT_CLOSE));
    f.advance(1);
    assert!(
        f.has(PILOT_CLOSE),
        "pilot closed at 3 s: {:?}",
        f.commands()
    );
    assert!(
        f.state.abort_indicator_latched(),
        "Abort dispatched after the pilot close"
    );
    assert_eq!(f.latch().unwrap().abort, overpressure::AbortStage::Aborted);
    // One window, one Abort.
    let after = f.commands().len();
    f.advance(5_000);
    assert_eq!(f.commands().len(), after);
}

#[tokio::test]
async fn relief_then_rising_to_abort_escalates_once() {
    let mut f = Fixture::new().await;
    f.lead(870.0);
    f.sample(880.0);
    assert!(f.latch().is_some() && !f.has(PILOT_OPEN));
    f.sample(951.0);
    for _ in 0..12 {
        f.sample(952.0);
        assert!(!f.has(PILOT_OPEN), "abort pressure needs its own 250 ms");
    }
    f.sample(955.0);
    assert!(f.has(PILOT_OPEN));
    f.advance(3_000);
    assert!(f.has(PILOT_CLOSE) && f.state.abort_indicator_latched());
}

#[tokio::test]
async fn after_launch_admission_overpressure_only_alarms() {
    let mut f = Fixture::new().await;
    f.state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    f.lead(960.0);
    f.sample(990.0);
    f.advance(4_000);
    assert!(
        f.commands().is_empty(),
        "no valve action after T0: {:?}",
        f.commands()
    );
    assert!(!f.state.abort_indicator_latched());
    let latch = f.latch().expect("alarm latched");
    assert!(!latch.relief_commanded);
    assert!(
        latch
            .message
            .contains("main valve is already open for firing")
    );
    // An alarm-only latch never blocks the pilot or other burn controls.
    assert_ne!(
        overpressure::command_allowed(&f.state.gse.lock().unwrap(), &TelemetryCommand::Pilot),
        Some(false)
    );
}

/// The main-valve window ends after launch (a Launch on record): no pilot
/// close and no Abort, only what was already done before it, and the
/// operator is told once.
#[tokio::test]
async fn a_main_valve_window_ending_after_launch_sends_no_pilot_close_or_abort() {
    let mut f = Fixture::new().await;
    f.lead(960.0);
    f.sample(965.0);
    assert!(f.has(PILOT_OPEN), "main valve opened");
    let before = f.commands().len();
    f.state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    f.advance(3_000);
    f.advance(5_000);
    assert!(
        !f.has(PILOT_CLOSE),
        "no pilot close after launch: {:?}",
        f.commands()
    );
    assert_eq!(f.commands().len(), before, "{:?}", f.commands());
    assert!(!f.state.abort_indicator_latched());
    assert_eq!(f.latch().unwrap().abort, overpressure::AbortStage::Aborted);
    let notices = f
        .state
        .notifications_snapshot()
        .iter()
        .filter(|n| {
            n.message.contains(
                "main-valve window ended after launch: PILOT left open, no automatic Abort",
            )
        })
        .count();
    assert_eq!(notices, 1, "{:?}", f.state.notifications_snapshot());
}

/// An FC that reports a flight phase on the pad, with no Launch on record,
/// does not stop the main-valve window from closing PILOT. The broadcast
/// Abort is still refused by the FC's post-launch report (shared decision).
#[tokio::test]
async fn an_fc_misreporting_flight_on_the_pad_does_not_leave_pilot_open() {
    let mut f = Fixture::new().await;
    f.lead(960.0);
    f.sample(965.0);
    assert!(f.has(PILOT_OPEN), "main valve opened");
    crate::fc_phase::observe(
        &f.state,
        FlightState::InFlight as u8,
        crate::fc_phase::Source::FcFlightState,
        1,
    );
    f.advance(3_000);
    assert!(
        f.position(PILOT_CLOSE) > f.position(PILOT_OPEN),
        "PILOT closed at the end of the window: {:?}",
        f.commands()
    );
    assert_eq!(f.latch().unwrap().abort, overpressure::AbortStage::Aborted);
}

#[tokio::test]
async fn latched_error_blocks_reclosure_until_acknowledged_below_relief() {
    let mut f = Fixture::new().await;
    f.lead(900.0);
    f.sample(900.0);
    {
        let mut rt = f.state.gse.lock().unwrap();
        for (key, open) in KEYS.into_iter().zip([false, true, true, false, false]) {
            rt.observe_valve(key, open);
        }
    }
    let allowed = |cmd| overpressure::command_allowed(&f.state.gse.lock().unwrap(), &cmd);
    assert_eq!(
        allowed(TelemetryCommand::Dump),
        Some(false),
        "cannot close dump"
    );
    assert_eq!(
        allowed(TelemetryCommand::NormallyOpen),
        Some(false),
        "cannot close vent"
    );
    assert_eq!(
        allowed(TelemetryCommand::Nitrous),
        Some(false),
        "cannot open nitrous"
    );
    assert_eq!(allowed(TelemetryCommand::Nitrogen), Some(false));
    assert_eq!(allowed(TelemetryCommand::NitrousClose), Some(true));
    assert_eq!(allowed(TelemetryCommand::StartFill), Some(false));
    assert_eq!(allowed(TelemetryCommand::PauseFill), Some(false));
    assert_eq!(allowed(TelemetryCommand::Turbocharge), Some(false));
    assert_eq!(allowed(TelemetryCommand::Abort), Some(true));
    // Still high: acknowledgement refused.
    assert!(overpressure::acknowledge(&f.state).is_err());
    let before = f.commands().len();
    for _ in 0..20 {
        f.sample(400.0);
        tick(&f.state, true);
        pump_test_link(&f.state, &f.peer);
    }
    assert_eq!(f.commands().len(), before, "never re-closed automatically");
    assert!(f.latch().is_some(), "stays latched after pressure drops");
    // Stale reading cannot acknowledge.
    f.now += 3_000;
    f.state.gse.lock().unwrap().test_now_ms = Some(f.now);
    assert!(overpressure::acknowledge(&f.state).is_err());
    f.sample(400.0);
    overpressure::acknowledge(&f.state).unwrap();
    assert!(f.latch().is_none());
    assert_eq!(
        overpressure::command_allowed(&f.state.gse.lock().unwrap(), &TelemetryCommand::Dump),
        None
    );
    assert_eq!(
        f.commands().len(),
        before,
        "acknowledgement commands nothing"
    );
}

#[tokio::test]
async fn acknowledgement_is_refused_during_the_main_valve_window() {
    let mut f = Fixture::new().await;
    f.lead(960.0);
    f.sample(960.0);
    f.sample(100.0);
    assert!(overpressure::acknowledge(&f.state).is_err());
    f.advance(3_000);
    f.sample(100.0);
    overpressure::acknowledge(&f.state).unwrap();
}

#[tokio::test]
async fn invalid_threshold_settings_fall_back_to_the_defaults() {
    let mut f = Fixture::new().await;
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.config.overpressure_relief_psi = 2_000.0;
        rt.engine.config.overpressure_abort_psi = 1_000.0;
    }
    f.lead(860.0);
    f.sample(860.0);
    assert!(f.latch().is_some());
}

#[tokio::test]
async fn configured_thresholds_and_window_are_used() {
    let mut f = Fixture::new().await;
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.config.overpressure_relief_psi = 700.0;
        rt.engine.config.overpressure_abort_psi = 800.0;
        rt.engine.config.overpressure_pilot_ms = 1_000;
    }
    f.lead(805.0);
    f.sample(805.0);
    assert!(f.has(PILOT_OPEN));
    f.advance(980);
    assert!(!f.has(PILOT_CLOSE));
    f.advance(20);
    assert!(f.has(PILOT_CLOSE));
}

#[test]
fn older_clients_saving_settings_keep_the_overpressure_thresholds_and_launch_mass_window() {
    let current = Config {
        overpressure_relief_psi: 800.0,
        overpressure_abort_psi: 900.0,
        overpressure_pilot_ms: 2_000,
        tank_rating_psi: Some(1_000.0),
        launch_mass_min_kg: 3.5,
        launch_mass_max_kg: 9.5,
        ..Config::default()
    };
    let mut legacy = serde_json::to_value(Config::default()).unwrap();
    for key in KEPT_CONFIG_KEYS {
        legacy.as_object_mut().unwrap().remove(key);
    }
    let saved = config_from_request(&current, legacy).unwrap();
    assert_eq!(saved.overpressure_relief_psi, 800.0);
    assert_eq!(saved.overpressure_abort_psi, 900.0);
    assert_eq!(saved.overpressure_pilot_ms, 2_000);
    assert_eq!(saved.tank_rating_psi, Some(1_000.0));
    assert_eq!(
        (saved.launch_mass_min_kg, saved.launch_mass_max_kg),
        (3.5, 9.5)
    );
    let explicit = serde_json::to_value(Config::default()).unwrap();
    assert_eq!(
        config_from_request(&current, explicit)
            .unwrap()
            .overpressure_relief_psi,
        850.0
    );
    assert!(config_from_request(&current, serde_json::json!({"unknown": 1})).is_err());
}

const BOARD_ACK: (&str, u8) = ("VALVE_COMMAND", overpressure::BOARD_ACK_COMMAND);

impl Fixture {
    fn board(&mut self, text: &str) -> Option<String> {
        let shown = overpressure::board_warning(&self.state, text);
        pump_test_link(&self.state, &self.peer);
        shown
    }
    fn allowed(&self, cmd: TelemetryCommand) -> Option<bool> {
        overpressure::command_allowed(&self.state.gse.lock().unwrap(), &cmd)
    }
}

impl Fixture {
    /// Raw wire payloads of every Actuator Board overpressure abort sent.
    fn ab_aborts(&self) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, bytes)| kind == "ACTUATOR_COMMAND" && bytes[..] == [0x90])
            .count()
    }
}

impl Fixture {
    /// One valve-board sample `dt` ms after the previous, evaluated without
    /// pumping the link (long traces).
    fn quiet_sample(&mut self, psi: f32, dt: u64) {
        self.now += dt;
        {
            let mut rt = self.state.gse.lock().unwrap();
            rt.test_now_ms = Some(self.now);
            rt.valve_pressure = Some(Sample {
                value: psi,
                at_ms: self.now,
            });
        }
        overpressure::evaluate(&self.state);
    }
    fn status(&self) -> serde_json::Value {
        let rt = self.state.gse.lock().unwrap();
        let mut response = serde_json::json!({});
        overpressure::decorate_status(&rt, true, &mut response);
        response
    }
}

const SUSTAIN: u64 = overpressure::SUSTAIN_MS;

impl Fixture {
    fn trusted(&self) -> bool {
        self.state.gse.lock().unwrap().overpressure.lock().trusted
    }
    /// Nothing but the untrusted supply closes was commanded: no relief, no
    /// Actuator Board abort, no main valve, no latch, no Abort.
    fn only_supply_closes(&self) -> bool {
        self.commands()
            .iter()
            .all(|(k, c)| k == "ACTUATOR_COMMAND" && (*c == 12 || *c == 13))
            && self.latch().is_none()
            && !self.state.abort_indicator_latched()
    }
    /// A climb at `step` psi per 20 ms from `from` to 900 psi, with the PT's
    /// noise, until relief trips. Returns (start of the last unbroken run of
    /// readings at or above 850 psi, time relief tripped, time trusted).
    fn climb_to_relief(&mut self, from: f32, step: f32, noise: &mut Noise) -> (u64, u64, u64) {
        let (mut psi, mut run, mut trusted) = (from, None, None);
        let start = self.now;
        while !self.has(DUMP_OPEN) {
            psi = (psi + step).min(900.0);
            let read = (psi + noise.next()).max(0.0);
            self.sample(read);
            run = if read >= 850.0 {
                run.or(Some(self.now))
            } else {
                None
            };
            if self.trusted() && trusted.is_none() {
                trusted = Some(self.now);
            }
            assert!(self.now - start < 60_000, "never tripped");
        }
        (run.unwrap(), self.now, trusted.unwrap())
    }
}

/// The PT's measured noise: up to 20 psi either way, connected or floating
/// (deterministic).
struct Noise(u32);
impl Noise {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((self.0 >> 8) % 41) as f32 - 20.0
    }
}

impl Fixture {
    /// The row is active (a resolved row leaves the current conditions).
    fn degraded_row(&self) -> bool {
        overpressure::publish_degraded(&self.state);
        self.state
            .alert_conditions
            .current_state(crate::alert_conditions::Key::TankOverpressureProtectionDegraded)
            == Some(crate::alert_conditions::ConditionState::Active)
    }
    fn refused_while_degraded(&self, cmd: TelemetryCommand) -> Option<String> {
        overpressure::degraded_refusal(&self.state.gse.lock().unwrap(), &cmd)
    }
}

mod actuator_board_abort;
mod board_reports;
mod fc_hold;
mod sensor_faults;
mod trust;

/// A Valve Board clock 2.5 s behind network time (time sync not converged
/// after the station's clock was stepped): every tank reading looks 2.5 s
/// old, past the 2 s freshness window. With the board's measured lag taken
/// out (network_stamp::board_lag) the live stream stays fresh and trusted;
/// without it protection reads as degraded. Either way, a stream that stops
/// still degrades protection.
#[test]
fn a_lagging_valve_board_clock_keeps_live_tank_pressure_fresh_and_a_stop_still_degrades() {
    use crate::network_stamp::{Stamp, board_lag::Lags};
    let t = overpressure::Thresholds {
        relief_psi: 850.0,
        abort_psi: 950.0,
        pilot_ms: 1_000,
    };
    for corrected in [false, true] {
        let mut lags = Lags::default();
        let mut monitor = overpressure::Monitor::default();
        let mut now = 10_000u64;
        // In step before the station's clock step (epoch 0).
        for _ in 0..50 {
            now += 20;
            let source = Stamp::new(0, 1_800_000_000_000 + now as i64);
            let mut receipt = source.ms + 10;
            if corrected {
                receipt -= lags.observe("VB", 0, 10, now);
            }
            let sample = crate::gse::source_age_for_test(source, receipt).map(|age| Sample {
                value: 300.0,
                at_ms: now - age,
            });
            monitor.observe(sample, now, &t);
        }
        // After it (epoch 1) the board runs 2.5 s behind.
        for _ in 0..(12_000 / 20) {
            now += 20;
            let source = Stamp::new(1, 1_800_000_000_000 + now as i64);
            let age = 2_500 + (now / 20 % 4) as i64 * 5;
            let mut receipt = source.ms + age;
            if corrected {
                receipt -= lags.observe("VB", 1, age, now);
            }
            let sample = crate::gse::source_age_for_test(source, receipt).map(|age| Sample {
                value: 300.0,
                at_ms: now - age,
            });
            monitor.observe(sample, now, &t);
        }
        if corrected {
            assert_eq!(monitor.degraded(now), None, "live data is fresh");
        } else {
            let why = monitor.degraded(now).unwrap_or_default();
            assert!(
                why.contains("no fresh tank pressure reading"),
                "the uncorrected lag reads as stale: {why}"
            );
        }
        now += 2_100;
        monitor.observe(None, now, &t);
        let why = monitor.degraded(now).unwrap_or_default();
        assert!(
            why.contains("no fresh tank pressure reading"),
            "corrected={corrected}: a stopped stream still degrades: {why}"
        );
    }
}

/// The Nitrogen/Nitrous dispatch arm of the command loop: during a seeded FC
/// hold an open without an admitted confirmation is not sent (a warning says
/// why); one with it goes on to dispatch and uses the permit up.
#[tokio::test]
async fn the_command_loop_sends_a_supply_open_only_with_its_permit() {
    // Testing can route the press to the flight model, HITL adds its own
    // button interlock: the dispatch arm is the same code in every mode.
    crate::mode_suite!(Normal);
    let mut state = crate::state::tests::test_app_state().await;
    // The action policy allows the press (the arm, not the policy, is tested).
    let mut policy = crate::sequences::default_action_policy();
    policy.software_buttons_enabled = true;
    for control in &mut policy.controls {
        if control.cmd == "Nitrogen" {
            control.enabled = true;
        }
    }
    state.set_action_policy(policy);
    let (commands, receiver) = tokio::sync::mpsc::channel(8);
    Arc::get_mut(&mut state).unwrap().cmd_tx = commands.clone();
    let generation = crate::gse::automatic_generation(&state);
    state.fc_phase.seed_hold_for_test(generation);
    // Closed and confirmed: a toggle opens. Nitrous reads closed (the supply
    // interlock), refreshed before each press.
    state.set_umbilical_valve_state(9, false);
    state.set_umbilical_valve_state(10, false);
    let queue = |command: TelemetryCommand| {
        commands
            .try_send(TelemetryCommand::QueuedOperator {
                launch_hold: None,
                recovery_origin: None,
                launch_revision: None,
                generation,
                command: Box::new(command),
                plumbing_origin: None,
            })
            .unwrap();
    };
    let refusals = |state: &AppState| {
        state
            .notifications_snapshot()
            .iter()
            .filter(|n| {
                n.message
                    .contains("Nitrogen not sent: confirmation required")
            })
            .count()
    };
    let (_db_tx, db_rx) = tokio::sync::mpsc::channel(8);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        state.clone(),
        router,
        vec![],
        receiver,
        db_rx,
        state.shutdown_subscribe(),
    ));
    let processed = |state: Arc<AppState>| async move {
        // Postinit follows: once it is seen, the press before it was handled.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state
                .last_command_ms
                .lock()
                .unwrap()
                .remove("Postinit")
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    };
    // The loop running first.
    queue(TelemetryCommand::Postinit);
    let warm = processed(state.clone()).await;
    state.set_umbilical_valve_state(10, false);
    queue(TelemetryCommand::Nitrogen);
    queue(TelemetryCommand::Postinit);
    let first = processed(state.clone()).await;
    let unpermitted = refusals(&state);
    state.fc_phase.permit_supply_open(0);
    state.set_umbilical_valve_state(10, false);
    queue(TelemetryCommand::Nitrogen);
    queue(TelemetryCommand::Postinit);
    let second = processed(state.clone()).await;
    let permitted = refusals(&state);
    let left = state
        .fc_phase
        .take_supply_open_permit(0, crate::gse::overpressure::SUPPLY_OPEN_PERMIT);
    // A close of that supply drops a leftover permit.
    state.fc_phase.permit_supply_open(0);
    queue(TelemetryCommand::NitrogenClose);
    queue(TelemetryCommand::Postinit);
    let third = processed(state.clone()).await;
    let after_close = state
        .fc_phase
        .take_supply_open_permit(0, crate::gse::overpressure::SUPPLY_OPEN_PERMIT);
    // A press dropped before its arm (its manual claim refused: another
    // generation) takes its permit with it.
    state.fc_phase.permit_supply_open(0);
    commands
        .try_send(TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            launch_revision: None,
            generation: generation + 1,
            command: Box::new(TelemetryCommand::Nitrogen),
            plumbing_origin: None,
        })
        .unwrap();
    queue(TelemetryCommand::Postinit);
    let fourth = processed(state.clone()).await;
    let after_drop = state
        .fc_phase
        .take_supply_open_permit(0, crate::gse::overpressure::SUPPLY_OPEN_PERMIT);
    state.request_shutdown();
    worker.await.unwrap();
    assert!(
        warm && first && second && third && fourth,
        "the loop handled every press"
    );
    assert!(!after_close, "a close drops the permit");
    assert!(!after_drop, "a dropped press drops the permit");
    let notes: Vec<_> = state
        .notifications_snapshot()
        .into_iter()
        .map(|n| n.message)
        .collect();
    assert_eq!(
        unpermitted, 1,
        "the unpermitted open is not sent: {notes:?}"
    );
    assert_eq!(permitted, 1, "the permitted open went on to dispatch");
    assert!(!left, "the permit was used up");
}

/// An admitted confirmation lets its dispatch open for 10 s, once; a close
/// of that supply drops it.
#[tokio::test]
async fn a_supply_open_permit_expires_and_a_close_drops_it() {
    let state = crate::state::tests::test_app_state().await;
    assert_eq!(
        crate::gse::overpressure::SUPPLY_OPEN_PERMIT,
        std::time::Duration::from_secs(10)
    );
    state.fc_phase.permit_supply_open(1);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !state
            .fc_phase
            .take_supply_open_permit(1, std::time::Duration::from_millis(10)),
        "older than the window: expired"
    );
    state.fc_phase.permit_supply_open(1);
    assert!(
        state
            .fc_phase
            .take_supply_open_permit(1, crate::gse::overpressure::SUPPLY_OPEN_PERMIT)
    );
    // Any press of that supply leaving the queue takes it: a close too.
    state.fc_phase.permit_supply_open(1);
    assert!(crate::gse::overpressure::take_dequeued_supply_permit(
        &state,
        &TelemetryCommand::NitrousClose
    ));
    assert!(
        !state
            .fc_phase
            .take_supply_open_permit(1, crate::gse::overpressure::SUPPLY_OPEN_PERMIT)
    );
}
