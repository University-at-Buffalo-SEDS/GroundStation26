// Safety rule catalog entries (included by safety_catalog.rs). Keep each
// entry in step with the function named in `enforced_in`.

const TANK: &[Spec] = &[
    Spec {
        id: "overpressure-relief",
        title: "Tank overpressure relief",
        summary: "At or above {gse.overpressure_relief_psi} psi valve-board tank pressure, in every mode and state before Launch, the station closes Nitrous and Nitrogen, opens Dump and Vent, puts the Actuator Board in its Abort safe state, and latches an error.",
        details: &[
            "Order: Nitrous close, Nitrogen close, Dump open, Vent open, then the Actuator Board overpressure abort (automatic ACTUATOR_COMMAND 16): Nitrogen and Nitrous closed, igniter off, fill-line retraction stopped and unpowered, all AB outputs off. These are abort-safe directions and are sent even after a Stop or Abort.",
            "The Actuator Board command does not touch the Valve Board; no broadcast Abort is sent at this stage. Recovery is Reset all boards, as for any Abort.",
            "It overrides every sequence, pause, hold, Turbocharge, fill trim and Cold Flow: they are retired and nothing re-closes the relief path automatically.",
            "While latched, only relief-direction controls are accepted (close a supply, open Dump/Vent, close PILOT, Abort). Sequences, Turbocharge and Launch are refused.",
            "Tank rating (optional): {gse.tank_rating_psi} psi. Both thresholds must stay below it.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:decide",
            "backend/src/gse/overpressure.rs:act",
            "backend/src/gse/overpressure.rs:command_allowed",
        ],
        config_keys: &["gse.overpressure_relief_psi", "gse.tank_rating_psi"],
    },
    Spec {
        id: "overpressure-abort",
        title: "Tank overpressure abort",
        summary: "At or above {gse.overpressure_abort_psi} psi the station puts the Actuator Board in its Abort safe state at once, opens the main valve (PILOT) for {gse.overpressure_pilot_ms} ms, then closes PILOT and sends Abort.",
        details: &[
            "Order: relief (as above), PILOT open, and the Actuator Board overpressure abort immediately if the relief stage has not already sent it; after the window: PILOT close, then the broadcast automatic Abort. The Actuator Board command never touches PILOT, so it does not wait. The broadcast Abort is sent only after the window, so neither the station's abort fence nor the Valve Board's abort safe state (which closes PILOT) can cut it short.",
            "If Abort is not admitted (already aborted, Stop pending, Launch admitted) the station alarms; Dump and Vent stay open.",
            "While a Launch, another abort's record or a Clear GSE abort is being saved, the Abort is owed: it is sent once that is done (not after a saved Launch), and PILOT is not opened again.",
            "Detection, relief and Abort wait for no disk: they run on a thread of their own, from the readings as the radio or umbilical delivers them (the only source while that thread runs). Only while a Launch is being saved is nothing judged; the readings are judged when the save ends.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:decide",
            "backend/src/gse/overpressure.rs:send_abort",
        ],
        config_keys: &["gse.overpressure_abort_psi", "gse.overpressure_pilot_ms"],
    },
    Spec {
        id: "overpressure-after-t0",
        title: "Overpressure after T0",
        summary: "From Launch admission (or test-fire Fire commitment) onward the station only logs and alarms: PILOT is already open for firing, so no valve action, no Actuator Board overpressure abort and no Abort.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:launched",
            "backend/src/gse/overpressure.rs:burning",
        ],
        config_keys: &[],
    },
    Spec {
        id: "overpressure-debounce",
        title: "Overpressure sustained time and freshness",
        summary: "A threshold trips only when fresh valve-board readings stay at or above it continuously for {station.overpressure_sustain_ms} ms, measured on capture timestamps (about 13 samples at 50 Hz). Brief spikes, repeated captures and samples older than {station.pressure_fresh_ms} ms never trip.",
        details: &[
            "Real tank pressure rises over seconds; a floating transducer input or a solenoid switching glitch lasts tens of milliseconds. A gap longer than the sustained time between readings restarts it.",
            "Only the valve-board OX_TANK_PRESSURE lane (legacy name FUEL_TANK_PRESSURE) is used; the station's calibrated IADC never substitutes.",
            "Invalid threshold settings fall back to 850/950 psi and 3 s: protection is never disabled.",
        ],
        modes: ALL,
        enforced_in: &["backend/src/gse/overpressure.rs:Monitor::observe"],
        config_keys: &[
            "station.overpressure_sustain_ms",
            "station.pressure_fresh_ms",
        ],
    },
    Spec {
        id: "overpressure-plausibility",
        title: "Implausible tank pressure sensor",
        summary: "A step of more than {station.overpressure_max_step_psi} psi per {station.overpressure_step_ms} ms between consecutive valve-board readings is not tank pressure (typically an unconnected, floating transducer). It resets the trip timers and is reported as \"tank pressure sensor implausible or not connected\", never as an overpressure. Readings count again only after {station.overpressure_settle_ms} ms with no further implausible step.",
        details: &[
            "The fault shows in the GSE panel and in /api/gse/status (overpressure.sensor), with the Valve Board's own sensor reports (invalid, stale, implausible).",
            "Acknowledging an overpressure latch is refused while readings settle.",
            "An implausible step also drops trust (see Tank pressure trust): a genuine high reading after it trips once it has held stable for {station.overpressure_trust_stable_ms} ms, then for the sustained time.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:Monitor::observe",
            "backend/src/gse/overpressure.rs:board_warning",
        ],
        config_keys: &[
            "station.overpressure_max_step_psi",
            "station.overpressure_step_ms",
            "station.overpressure_settle_ms",
            "station.overpressure_trust_stable_ms",
        ],
    },
    Spec {
        id: "overpressure-trust",
        title: "Tank pressure trust",
        summary: "A valve-board reading trips relief or abort only while the series is trusted; while it is untrusted (including a floating, disconnected transducer) nothing automatic acts on the tank pressure: no relief, no Actuator Board overpressure abort, no main valve, no Abort. Trust is lost on the first reading after the station or the Valve Board starts (a gap over {station.pressure_fresh_ms} ms), an invalid reading (NaN, negative, or the {station.overpressure_full_scale_psi} psi clamp of a railed or disconnected transducer), an implausible step, or a Valve Board sensor report (invalid, stale, implausible, untrusted).",
        details: &[
            "Trust is judged on a {station.overpressure_trust_filter_ms} ms low-pass trend, not single samples: the PT reads with up to 20 psi of noise, connected or floating. It is earned by the trend held stable for {station.overpressure_trust_stable_ms} ms at or above {station.overpressure_trust_floor_psi} psi (never more than {station.overpressure_trust_stable_drop_psi} psi below its highest in the window), the trend at or below {station.overpressure_trust_zero_psi} psi, or the trend below {station.overpressure_trust_floor_psi} psi.",
            "When the first reading after a start is above the abort pressure, only the stable window or about 0 psi earn trust: a transducer unplugged at power-up reads full scale and fades to 0, which keeps restarting the window, so it is trusted only at 0 psi.",
            "The reading that earns trust restarts the sustained time: a trip always needs that long of trusted readings. Real steady pressure at start trips the window plus the sustained time after its first reading.",
            "An untrusted reading at or above {gse.overpressure_relief_psi} psi for the sustained time only closes Nitrous and Nitrogen (before Launch) and warns. That is not an abort: no Dump or Vent relief, no Actuator Board abort, no main valve, no Abort.",
            "A jump that then holds, and a slow rise, are accepted as pressure once stable. A fill interrupted by one glitch above the floor keeps rising, which the window accepts, so its protection returns {station.overpressure_trust_stable_ms} ms later.",
            "/api/gse/status serves ox_tank_pt_trusted and ox_tank_pt_untrusted_reason (untrusted_startup, floating, invalid, stale, implausible, valve_board_untrusted). The fire tank-source choice reads it: floating marks the Valve Board PT floating, invalid, implausible and valve_board_untrusted mark it a sensor fault, so the fire uses the HTFP PT when one is usable; a start or a stale reading does not (docs/integration/htfp-live-ingest.md section 3).",
            "The floor is the N2O regulator setting (lowered to the relief pressure if that is configured lower). The Valve Board applies the same rule with the same values.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:Monitor::observe",
            "backend/src/gse/overpressure.rs:decide",
            "backend/src/gse/overpressure.rs:board_warning",
        ],
        config_keys: &[
            "station.pressure_fresh_ms",
            "station.overpressure_trust_filter_ms",
            "station.overpressure_trust_stable_ms",
            "station.overpressure_trust_stable_drop_psi",
            "station.overpressure_trust_zero_psi",
            "station.overpressure_trust_floor_psi",
            "station.overpressure_full_scale_psi",
            "gse.overpressure_relief_psi",
        ],
    },
    Spec {
        id: "overpressure-degraded",
        title: "Tank overpressure protection degraded",
        summary: "While the tank pressure is not trusted (Tank pressure trust), a persistent alarm row says why, and starting or resuming a nitrous fill, N2 pressurisation and Turbocharge are refused with that reason. A running fill, N2 pressurisation or Turbocharge pauses with the supplies closed first, then every valve.",
        details: &[
            "The alarm clears only on fresh, trusted tank pressure. It is not raised before any reading has been seen.",
            "Abort, vent, dump, supply closes, Pause and Cancel are never refused by it.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/overpressure.rs:Monitor::degraded",
            "backend/src/gse/overpressure.rs:degraded_refusal",
            "backend/src/gse.rs:pause_while_protection_degraded",
        ],
        config_keys: &[],
    },
    Spec {
        id: "overpressure-latch",
        title: "Overpressure latched error",
        summary: "The error stays latched until an operator acknowledges it with a fresh reading below {gse.overpressure_relief_psi} psi (POST /api/gse/overpressure/acknowledge). Acknowledging commands nothing.",
        details: &["Refused while the PILOT window is running or when the reading is stale."],
        modes: ALL,
        enforced_in: &["backend/src/gse/overpressure.rs:acknowledge"],
        config_keys: &["gse.overpressure_relief_psi"],
    },
    Spec {
        id: "nitrous-overfill",
        title: "Nitrous overfill",
        summary: "At the nitrous fill limit (target + 50 psi, capped at the {gse.pressure_ceiling_psi} psi ceiling) an automatic fill relieves (Dump and Vent). Under manual control it only warns, once per excursion.",
        details: &[
            "Manual control means the station's automatic cutoff is off (HITL toggle) or the operator took manual valve control.",
            "The overpressure relief above still applies in every mode.",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::pressure_ceiling_reached",
            "backend/src/gse.rs:tick_inner",
            "backend/src/gse/turbocharge.rs:guard_closed_pressure",
        ],
        config_keys: &["gse.pressure_ceiling_psi"],
    },
    Spec {
        id: "valve-board-autonomy",
        title: "What the Valve Board enforces on its own",
        summary: "The Valve Board enforces tank overpressure itself, without the link: at or above 850 psi it opens Dump and Vent, commands the Actuator Board to close Nitrogen and Nitrous and sends it the overpressure abort, so the Actuator Board enters its Abort safe state (all AB outputs off, fill-line retraction stopped); at or above 950 psi it also opens PILOT for 3 s, then closes PILOT and takes its own Abort. On Abort or a 5 s heartbeat loss (between Idle and Launch) it forces Vent and Dump open and PILOT closed, then latches.",
        details: &[
            "Board thresholds are fixed at 850/950 psi and 3 s, with the same 250 ms sustained time, 150 psi per 20 ms plausibility limit and 1 s settle time as the station; this station's overpressure settings change only the station's own layer.",
            "From Launch admission (or flight state Launch onward) the board only reports. A full-scale, clamped or miscalibrated reading, or an implausible step (floating, unconnected transducer), is reported as a sensor fault and never trips.",
            "The board latch refuses closing Dump or Vent, opening PILOT and Launch admission until acknowledged with a fresh reading below 850 psi. The station adopts a reported board latch, refuses the same re-closes and forwards its acknowledgement.",
            "The Actuator Board drives Nitrogen, Nitrous and the igniter low on Abort. It acts on the overpressure abort (and on the Valve Board's tank overpressure Abort report) before Launch, Startup included, and ignores it after Launch.",
            "When the station adopts a board relief it had not latched itself, it also sends the Actuator Board overpressure abort (a harmless duplicate of the board's own).",
            "Requires Valve Board firmware with on-board overpressure protection.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/main_thread.c:main_thread_force_outputs_safe_off",
            "ValveBoard26/Core/Src/safety_thread.c",
            "ValveBoard26/Core/Src/main_thread.c:service_overpressure",
            "ValveBoard26/Core/Src/overpressure.c:overpressure_step",
            "backend/src/gse/overpressure.rs:board_warning",
        ],
        config_keys: &[],
    },
];

const FAILURES: &[Spec] = &[
    Spec {
        id: "failure-pause",
        title: "Failures that pause",
        summary: "A non-safety failure closes both supplies (Nitrogen first, Nitrous with it), then every valve, and holds Paused with fresh board confirmation. Notification: \"Sequence paused: <reason>. Review and Resume or Cancel.\"",
        details: &[
            "Pauses: valve acknowledgement timeouts; stale or missing pressure or mass; invalid limit settings; nitrogen step timeout; too few hold samples; fill not in its zero band; fill-trim data, acknowledgement, feedback or settling failures; Turbocharge interruption; lost fill-system connectivity during a sequence; unclassified board errors; automatic-zero failure; an unexpected supply-open report below the pressure limit.",
            "A pause whose own closure times out keeps re-closing rather than dumping. Launch is refused until the operator acknowledges (Pause, Resume or Cancel).",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::pause_for_failure",
            "backend/src/gse.rs:pause_for_failure",
            "backend/src/gse/operational_policy.rs:pause_or_relieve_unexpected_supply",
        ],
        config_keys: &[],
    },
    Spec {
        id: "failure-dump",
        title: "Failures that relieve",
        summary: "Physical hazards keep venting: pressure at the session ceiling (also while a pause is closing), a supply stuck open while pressure climbs, fill trim at its pressure or pulse limit, Turbocharge severe pressure, interlock or prelaunch loss during fill trim, operator Abort and Cancel.",
        details: &[
            "Interlock loss during a running sequence still relieves (kept as a stop gesture).",
            "With no sequence owning the valves, an unexpected supply opening latches and relieves; lost connectivity latches and closes supplies only.",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::fault",
            "shared/gse_sequence/src/fill_trim.rs:Controller::fail_hazard",
            "backend/src/gse/operational_policy.rs:operational_tick",
        ],
        config_keys: &["gse.pressure_ceiling_psi"],
    },
    Spec {
        id: "stuck-supply",
        title: "Stuck supply",
        summary: "If a supply still reports open after its close deadline ({station.valve_ack_timeout_ms} ms) while a pause closes, the station relieves only when tank pressure has risen {station.stuck_supply_pressure_rise_psi} psi or more since the pause began (or pressure is unknown); otherwise it keeps closing.",
        details: &[],
        modes: ALL,
        enforced_in: &["shared/gse_sequence/src/lib.rs:Engine::valve_ack_timeout"],
        config_keys: &[
            "station.valve_ack_timeout_ms",
            "station.stuck_supply_pressure_rise_psi",
        ],
    },
    Spec {
        id: "stale-data",
        title: "Stale data",
        summary: "Pressure and valve reports older than {station.pressure_fresh_ms} ms are not evidence. Stale data pauses an active sequence closed; an already-closed pause holds and notifies once.",
        details: &[],
        modes: ALL,
        enforced_in: &["shared/gse_sequence/src/lib.rs:Engine::tick"],
        config_keys: &["station.pressure_fresh_ms"],
    },
    Spec {
        id: "connectivity-loss",
        title: "Connectivity loss",
        summary: "The fill system is healthy only while the gateway, valve, actuator and DAQ boards were heard within {station.board_recent_ms} ms with routes to both valve endpoints. Loss during a sequence pauses closed; with no sequence it latches and closes supplies only.",
        details: &["Turbocharge requires current routes and cancels (pausing) when they change."],
        modes: NOT_HITL,
        enforced_in: &[
            "backend/src/gse/operational_policy.rs:operational_tick",
            "backend/src/gse/operational_policy.rs:topology",
        ],
        config_keys: &["station.board_recent_ms"],
    },
];

const SEQUENCES: &[Spec] = &[
    Spec {
        id: "nitrogen-hold",
        title: "Nitrogen test hold on failure",
        summary: "A leak verdict closes every valve, holds pressure and immediately prompts: \"Nitrogen test failed: <reason>. Holding pressure for leak search. Dump when ready.\" with Dump or Cold flow. It waits indefinitely for the choice.",
        details: &[
            "Dump opens Dump and Vent (never PILOT); the prompt stays open showing progress until the tank is inside its calibrated zero-pressure band (the empty-tank baseline noise band), then the run finishes and the prompt closes.",
            "Cancel opens Dump and Vent and ends the run at once; the prompt closes and venting continues in the background with normal status.",
            "A failed run never keeps an older nitrogen pass. Overpressure relief still applies.",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::hold_test_pressure",
            "shared/gse_sequence/src/lib.rs:Engine::request",
        ],
        config_keys: &["gse.nitrogen_target_psi"],
    },
    Spec {
        id: "nitrogen-hold-choice",
        title: "Cold flow or Dump at the top step",
        summary: "After the last hold passes (set point {gse.nitrogen_target_psi} psi above the empty-tank baseline) the test holds pressure and prompts for the Dump step or Cold flow.",
        details: &[
            "Cold flow from this prompt releases the pressure the test holds (capped at the set point); it never uses the standalone Auto Cold Flow target and never re-pressurises. It runs through the Cold Flow interlocks: PILOT opens only on explicit release (panel Launch can release it); its Cancel closes supplies and PILOT, then opens Dump and Vent.",
            "Dump vents to ~0 psi with the prompt open, then completes the nitrogen test (fill unlocked) and closes.",
            "Cancel ends the run at once with Dump and Vent open; the prompt closes.",
            "Standalone Auto Cold Flow keeps its own settings: it pressurises to its own target ({gse.cold_flow_target_psi} psi) before release.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/cold_flow.rs:start_target",
            "backend/src/gse/progress.rs:controls",
        ],
        config_keys: &["gse.nitrogen_target_psi", "gse.cold_flow_target_psi"],
    },
    Spec {
        id: "pause-resume-cancel",
        title: "Pause, Resume and Cancel",
        summary: "Pause closes supplies first, then every valve, and waits for fresh board confirmation. Cancel closes supplies and PILOT, then opens Dump and Vent and ends the run (the nitrogen test's prompt closes; venting continues). Resume re-checks interlocks, pressure and closed reports.",
        details: &[
            "Valve self-test and nitrogen test resume at the interrupted step (fresh settle and hold timers). Fill resumes through Start fill. Turbocharge cannot resume. Cold Flow resumes only after earlier commands retire.",
            "Resume waits until no earlier valve command is still being delivered.",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::request",
            "shared/gse_sequence/src/lib.rs:Engine::resume_test",
            "backend/src/gse/progress.rs:controls",
        ],
        config_keys: &[],
    },
    Spec {
        id: "turbocharge-limits",
        title: "Turbocharge limits",
        summary: "Turbocharge adds at most {gse.turbocharge_max_added_mass_kg} kg of nitrogen, holds pressure within a {gse.turbocharge_pressure_deadband_psi} psi deadband, and stays below the {gse.pressure_ceiling_psi} psi ceiling. It never admits nitrous.",
        details: &[
            "The first Turbocharge needs a nitrous mass of {gse.launch_mass_min_kg} to {gse.launch_mass_max_kg} kg; after that its own mass evidence applies.",
            "A Nitrogen-open command waits up to the acknowledgement deadline for the board to apply it; a supply still open after a close cancels immediately (pausing).",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/turbocharge.rs:Controller::tick",
            "backend/src/gse/turbocharge.rs:tick",
        ],
        config_keys: &[
            "gse.turbocharge_max_added_mass_kg",
            "gse.turbocharge_pressure_deadband_psi",
            "gse.pressure_ceiling_psi",
            "gse.launch_mass_min_kg",
            "gse.launch_mass_max_kg",
        ],
    },
    Spec {
        id: "fill-limits",
        title: "Fill tolerance, refill and overfill",
        summary: "Automatic cutoff at target + {gse.fill_overfill_kg} kg, settles {gse.fill_settle_ms} ms and must land within ±{gse.fill_tolerance_kg} kg. A Start fill within {station.refill_noop_kg} kg of the target (or above it) changes nothing.",
        details: &[
            "Nitrous target: {fill_targets.nitrous.target_mass_kg} kg at {fill_targets.nitrous.target_pressure_psi} psi.",
        ],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/fill_trim.rs:Controller::tick",
            "shared/gse_sequence/src/fill_resume.rs:resume_required",
        ],
        config_keys: &[
            "gse.fill_overfill_kg",
            "gse.fill_settle_ms",
            "gse.fill_tolerance_kg",
            "station.refill_noop_kg",
            "fill_targets.nitrous.target_mass_kg",
            "fill_targets.nitrous.target_pressure_psi",
        ],
    },
    Spec {
        id: "apogee-plan-apply",
        title: "Apogee plan: applying fill targets",
        summary: "An apogee plan only sets the nitrous fill mass and supercharge pressure targets (now {fill_targets.nitrous.target_mass_kg} kg and {fill_targets.nitrous.target_pressure_psi} psi); it never actuates anything. Applying needs an operator's confirmation and is refused in Test fire and Testing modes, outside Idle/PreFill, while a GSE sequence runs, and for an unreachable, stale or outdated plan.",
        details: &[
            "The targets are written through the same save path and validation as a manual fill-target edit, and each apply is logged with who, when and the plan's inputs.",
            "The supercharge target stays below the planner MEOP, the GSE pressure ceiling ({gse.pressure_ceiling_psi} psi) minus the {gse.turbocharge_pressure_deadband_psi} psi turbocharge deadband, and the overpressure relief ({gse.overpressure_relief_psi} psi) minus 50 psi.",
            "The fill target stays within the run tank's ullage limit at the warm-case temperature and above the planner's minimum fill.",
        ],
        modes: NOT_TEST_FIRE,
        enforced_in: &[
            "backend/src/apogee_planner.rs:apply_refusal",
            "backend/src/apogee_planner.rs:apply",
            "backend/src/apogee_planner/solver.rs:solve",
            "backend/src/web.rs:save_fill_targets",
        ],
        config_keys: &[
            "fill_targets.nitrous.target_mass_kg",
            "fill_targets.nitrous.target_pressure_psi",
            "gse.pressure_ceiling_psi",
            "gse.turbocharge_pressure_deadband_psi",
            "gse.overpressure_relief_psi",
        ],
    },
    Spec {
        id: "valve-freshness",
        title: "Valve feedback freshness",
        summary: "Only board reports newer than the command and younger than {station.valve_report_fresh_ms} ms confirm a valve. A requested state shows as unconfirmed for up to {station.unconfirmed_valve_timeout_ms} ms; acknowledgements time out after {station.valve_ack_timeout_ms} ms.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Engine::confirmed",
            "backend/src/state.rs:expire_pending_umbilical_valve_states",
        ],
        config_keys: &[
            "station.valve_report_fresh_ms",
            "station.unconfirmed_valve_timeout_ms",
            "station.valve_ack_timeout_ms",
        ],
    },
    Spec {
        id: "supply-interlock",
        title: "Supply interlock",
        summary: "Nitrogen cannot be opened during a nitrous session or unless Nitrous is freshly closed, and Nitrous cannot be opened unless Nitrogen is freshly closed (enforcement: {station.supply_enforcement_enabled}). Closes are always allowed.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse.rs:command_allowed",
            "backend/src/gse/operational_policy.rs:check_report_safety",
        ],
        config_keys: &["station.supply_enforcement_enabled"],
    },
];

const LAUNCH: &[Spec] = &[
    Spec {
        id: "launch-board-abort",
        title: "Board Abort blocks Launch",
        summary: "A board that reported Abort locks Launch. Boards that are absent do not.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "backend/src/board_abort.rs:blocked_message",
            "backend/src/board_abort.rs:validate_launch_revision",
        ],
        config_keys: &[],
    },
    Spec {
        id: "launch-lock-reset",
        title: "Launch lock after a launch attempt",
        summary: "Only a real Launch or Fire attempt locks Launch; a failed or unfinished board reset, an Abort or a T-clock reset never does. The lock releases when every board on the network has a fresh verified readback, taken at least 10 s after the attempt, that is not aborted, is in Startup or Idle with safe outputs, and has no unfinished recovery, while the station is in Startup or Idle; Reset all boards also releases it.",
        details: &[
            "A board that is not on the network does not block the release, but at least one board must be present; a board that reports Abort, missed the last reset or still needs recovery keeps Launch locked.",
            "HITL releases the lock whenever no board reports Abort and the station is in Startup or Idle; absent, unreachable or not-yet-read-back boards never hold it.",
            "Resetting only the T-clock changes none of these inputs and never unlocks Launch.",
            "While a board recovery is unfinished, Launch is refused with its own message until the recovery completes.",
            "A Launch that ends with none of its packets taken for sending reached no board: what the press recorded (the Fire stage, the inhibition and the lock) is undone and the journal keeps the attempt as refused and undone, so Launch is available again (\"Launch refused, nothing was sent; Launch is available again\"). Never once any packet was taken, and never after a newer Stop, Abort or reset or while an Abort is latched: Launch then stays locked.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/board_abort.rs:blocked_message",
            "backend/src/board_abort.rs:note_reset_completed",
            "backend/src/launch_history.rs:launch_locked",
            "backend/src/board_recovery.rs:try_release_launch_lock",
            "backend/src/gse.rs:launch_journal_block",
            "backend/src/gse/launch_undo.rs:undo_unsent_launch",
        ],
        config_keys: &[],
    },
    Spec {
        id: "launch-turbocharge",
        title: "No Launch while Turbocharge runs",
        summary: "Launch, GroundStationLaunch and the igniter sequence are refused while Turbocharge runs.",
        details: &[],
        modes: ALL,
        enforced_in: &["backend/src/gse.rs:command_allowed"],
        config_keys: &[],
    },
    Spec {
        id: "launch-failure-pause",
        title: "No Launch during a failure pause or overpressure",
        summary: "Launch is refused while a failure pause is held or a tank overpressure error is latched.",
        details: &[],
        modes: NOT_HITL,
        enforced_in: &[
            "backend/src/gse/operational_policy.rs:operational_launch_allowed",
            "backend/src/gse/overpressure.rs:command_allowed",
        ],
        config_keys: &[],
    },
    Spec {
        id: "launch-mass-window",
        title: "Nitrous mass for Launch",
        summary: "Plumbing retraction and Launch need a fresh nitrous mass of {gse.launch_mass_min_kg} to {gse.launch_mass_max_kg} kg, whatever the fill target is, and a completed fill to the current target.",
        details: &[
            "A mass older than 2 s or not a number refuses. With a negative target the load cell reads reversed, so the mass is compared in the target's sign.",
            "Mass lost after the fill does not block until it is below the minimum.",
            "After Turbocharge its own mass evidence (the recorded nitrous and added nitrogen) applies instead.",
            "The fill target is not limited by this window; it stays the automatic cutoff and hold level.",
            "HITL has no operational Launch gate, so the window does not apply there.",
        ],
        modes: NOT_HITL,
        enforced_in: &[
            "shared/gse_sequence/src/lib.rs:Config::launch_mass_ready",
            "backend/src/gse/operational_policy.rs:operational_launch_allowed",
            "backend/src/gse/operational_policy.rs:launch_mass_refusal",
        ],
        config_keys: &["gse.launch_mass_min_kg", "gse.launch_mass_max_kg"],
    },
    Spec {
        id: "launch-signoff",
        title: "Checklist sign-off before Launch",
        summary: "Launch requires every required checklist signed off and the qualification (self-test, nitrogen test or cold-flow override, fill target) complete, with fresh mass, pressure below its limit and every valve freshly closed.",
        details: &[
            "Flight additionally needs flight-computer routes and a rocket GPS lock.",
            "Test-fire has no separate sign-off rule beyond checklist enforcement.",
        ],
        modes: NOT_HITL,
        enforced_in: &["backend/src/gse/operational_policy.rs:operational_launch_allowed"],
        config_keys: &[],
    },
    Spec {
        id: "auto-zero-before-launch",
        title: "Zero before Launch (opt-in)",
        summary: "When enabled ({auto_zero.before_launch}), the station zeroes the 1000 kg loadcell and applies it to the DAQ before Launch is sent.",
        details: &["Automatic zero preference: {auto_zero.enabled}."],
        modes: ALL,
        enforced_in: &["backend/src/auto_zero.rs:before_launch"],
        config_keys: &["auto_zero.before_launch", "auto_zero.enabled"],
    },
    Spec {
        id: "qd-settle",
        title: "QD settlement (flight)",
        summary: "In flight mode a queued Launch waits for the QD retraction acknowledgement (timeout {station.qd_ack_timeout_ms} ms), then {station.qd_settle_ms} ms of settling, and re-checks every launch gate before dispatch. A superseded admission or changed prerequisite cancels it.",
        details: &[],
        modes: FLIGHT_ONLY,
        enforced_in: &[
            "shared/gse_sequence/src/qd_wait.rs:QdWait",
            "backend/src/gse/operational_policy.rs:operational_tick",
        ],
        config_keys: &["station.qd_settle_ms", "station.qd_ack_timeout_ms"],
    },
    Spec {
        id: "plumbing-retraction",
        title: "Plumbing retraction",
        summary: "Plumbing retraction is admitted only when launch is otherwise allowed; its completion timeout is {station.plumbing_completion_timeout_ms} ms (depends on the configured drive mode).",
        details: &[
            "The auxiliary drive powers the QD actuator for 25 s and then reports complete. Neither the Actuator Board nor the station can sense the actuator's limit switch or the QD: the operator checks by eye that it has disconnected. The station has no QD-disconnect confirmation or gate.",
        ],
        modes: NOT_HITL,
        enforced_in: &[
            "backend/src/gse/operational_policy.rs:handle_operational_command",
            "backend/src/actuator_plumbing/mod.rs:completion_timeout_ms",
        ],
        config_keys: &["station.plumbing_completion_timeout_ms"],
    },
];

const STOP: &[Spec] = &[
    Spec {
        id: "automatic-abort",
        title: "Automatic abort",
        summary: "Before Launch the safety task aborts when a board other than the Valve Board has been silent for {station.board_offline_abort_ms} ms (shown offline after {station.board_offline_display_ms} ms). Disconnect aborts arm in the Idle mission phase, once every required board has been seen, and never apply in Startup. Unclassified board errors pause the sequence instead of aborting.",
        details: &[
            "Normal, testing and integrated ground test modes only: the safety task does not run in HITL or test-fire mode. The thresholds are fixed in code.",
            "An automatic abort is sent before it is saved and waits for no disk. Launch and Fire are refused from the moment it is decided. Clear GSE abort is refused until its record is saved (or the save failed), so the clear is always saved after it.",
            "If power is lost after the Abort was sent and before its record was saved, the station restarts as it was last saved, without this abort latched. The boards that received the Abort stay aborted.",
        ],
        modes: FLIGHT,
        enforced_in: &[
            "backend/src/safety_task.rs:abort_watch",
            "backend/src/gse/automatic_abort.rs:claim_from_source",
            "backend/src/gse/automatic_abort.rs:send_claimed",
        ],
        config_keys: &[
            "station.board_offline_abort_ms",
            "station.board_offline_display_ms",
        ],
    },
    Spec {
        id: "no-automatic-abort-after-launch",
        title: "No automatic abort after Launch",
        summary: "From Launch admission onward (the Launch, In flight and Landed mission phases) the station issues no automatic abort of any kind, valve correction or sequence action. Disconnect aborts apply only in Idle and Fill. Operator Abort and Stop stay available.",
        details: &[
            "Covered paths: board-offline (disconnect) aborts, unclassified-fault and ADC/tare-failure aborts, tank overpressure abort and the Actuator Board overpressure abort, queued automatic aborts and automatic supply closes, and acceptance of observed automatic aborts.",
            "A Launch is admitted just before it is saved. An automatic abort, or an automatic supply close, that comes up while the save runs (or while a station mode change restores the qualification) waits for it: not sent if the Launch was saved, sent if the save failed.",
            "The one automatic valve action after Launch is the Valve Board's own auto-vent once its link or continuity has been lost for 150 s (never before Launch + 60 s); it is not an Abort. See \"Valve Board auto-vent after Launch\".",
            "The one exception is a Launch the boards received only in part: see \"Partly delivered Launch is aborted\".",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse/automatic_abort.rs:stage_allows_automatic_abort",
            "backend/src/gse/automatic_abort.rs:admit_launch",
            "backend/src/gse.rs:automatic_abort_allowed",
            "backend/src/mission_phase.rs:MissionPhase::automatic_aborts_allowed",
        ],
        config_keys: &[],
    },
    Spec {
        id: "launch-partial-delivery-abort",
        title: "Partly delivered Launch is aborted",
        summary: "If only some of a Launch's packets are taken for sending (the Valve Board's Sequence is always the last and so is among those missing), the station keeps offering the rest for up to 1 s from the first attempt. If they still do not all get in, it sends Abort to every board and shows the Launch as aborted: \"Launch only partly delivered (k/N): aborted so every board agrees\".",
        details: &[
            "The Abort goes through the operator Abort dispatch, which waits for no disk. A Stop or Abort already pressed is not pressed again.",
            "Between attempts the station holds no lock, and every attempt re-checks Stop, Abort, board proofs and routes, so an Abort is never delayed by it.",
            "A Launch none of whose packets got in after that time is refused with nothing sent, and what its press recorded is undone so Launch is available again (see \"Launch lock after a launch attempt\"); after a newer Stop or Abort it stays locked.",
            "Once every packet is taken, the station stands behind the Launch: a late local failure (recovery admission closed, or the Launch state could not be saved) still publishes Launch locally and raises a warning naming it. Only a newer Stop or Abort keeps it from publishing Launch.",
            "The Launch state is saved after the local publication, outside the operator command gate, so a slow disk holds back no other command; an Abort's Aborted saved before it is never overwritten, and one saved after it replaces it.",
        ],
        modes: ALL,
        enforced_in: &["backend/src/gse.rs:queue_prepared_launch_packets"],
        config_keys: &[],
    },
    Spec {
        id: "manual-stop",
        title: "Manual Stop and Abort",
        summary: "Stop/Abort is admitted ahead of other commands, retires every automatic owner and latches the abort indicator; afterwards only abort-safe outputs (close supplies or PILOT, open Dump or Vent, igniter off, the Actuator Board overpressure abort) are sent until the abort is cleared.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "backend/src/gse.rs:abort_safe_control",
            "backend/src/gse.rs:handle_command_inner",
            "backend/src/gse.rs:clear_abort",
        ],
        config_keys: &[],
    },
    Spec {
        id: "reset-all-boards",
        title: "Reset all boards",
        summary: "Reset all boards resets every present board into its safe outputs: Valve Board Vent and Dump open, PILOT off; Actuator Board and flight computer all outputs off (supplies and igniter off). These are commanded registers, not verified positions.",
        details: &[
            "On Abort the Actuator Board also drives supplies and igniter low and puts the plumbing stepper to sleep.",
            "The flight computer's reset to Startup also cancels its evaluation: the estimator stops and its flight memory (filter history, extremes, sensor plausibility, break-up detector, drogue timer, sensor-failure counts and thresholds) returns to its boot values, so nothing from a previous evaluation survives. No separate FC command is sent for it (the operator Evaluation Abort is retired).",
            "Every selected board receives its request at the same time, right after confirmation, carrying one confirmation timestamp; each board is still proven by its own fresh query, its own reply and a fresh final readback, and boards accept the request for up to 15 s.",
            "If a reset does not finish, a board of it that later reads back healthy (not aborted, Startup or Idle, safe outputs, and either the same boot with the same or a newer recovery epoch, or a new boot after a power cycle) no longer needs recovery. A retry may cover any single board: boards it leaves out stay part of the unfinished recovery, and the station stays closed until every one of them reads back healthy. Then the recovery finishes by itself; a real Launch attempt still keeps Launch locked. A board the station mode does not use (the AV bay in test fire) is never carried in an unfinished recovery. An administrator may finish an unfinished recovery without boards that have been off the network longer than the board-seen timeout, once every board on the network reads back healthy; the decision names those boards and is recorded in the launch journal, and nothing is sent to any board.",
            "Before touching any board, recovery waits until no control frame is still in flight to the boards it resets, or to the relay that carries traffic to them (the RF Board for the AV bay, the Gateway Board for the fill boards). Traffic owed only to other boards does not hold it. A phase or settings publication, or an earlier recovery query, still unacknowledged after 3 s is superseded by the recovery's own request; an undelivered Abort is waited for up to 12 s; an undelivered valve, actuator or flight command is never superseded. When it gives up, it names the frame and the boards it is owed to.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/board_recovery.rs:safe_output_mask",
            "backend/src/board_abort.rs:note_reset_completed",
            "backend/src/board_recovery.rs:pending_target_satisfied",
            "backend/src/board_recovery/coordinator.rs:quiesce_blockers",
            "backend/src/board_recovery/coordinator.rs:complete_satisfied_pending",
            "backend/src/board_recovery/coordinator.rs:finish_without_absent",
        ],
        config_keys: &[],
    },
    Spec {
        id: "recover-station",
        title: "Recover station",
        summary: "Recover station clears the station's own operator-Abort latch without resetting any board, and returns an Aborted station to Startup (Idle in HITL), once every board has been recovered on its own. Nothing is sent to any board except the station's own FLIGHT_STATE.",
        details: &[
            "Refused while any board this mode uses that is on the network still reports Abort, or its latest recovery readback shows Abort or is not fresh, healthy, in Startup or Idle with safe outputs. A board off the network, or one the mode does not use, does not hold it.",
            "Refused while an Actuator or Valve Board still reads back Launch (its launch latch needs Reset all boards), while a board recovery is being prepared or running or is unfinished, while the GSE automatic abort is latched (Clear GSE abort first), while a sequence or cold flow runs, and while an Abort, valve, actuator or flight command is still owed to a board.",
            "An Abort or a Stop arriving while it is checked makes it refuse; one arriving after it latches again. The action is recorded in the launch journal under the operator's name; the published FLIGHT_STATE is what a restart restores.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/board_recovery/station_recover.rs:block_reason",
            "backend/src/gse.rs:commit_station_recovery",
        ],
        config_keys: &[],
    },
    Spec {
        id: "radio-reject-test",
        title: "Radio test: reject the direct AV-bay link",
        summary: "A ground test of the RRLS: the primary's radio driver drops what it hears from the AV bay and sends it nothing directly. Force relay keeps the RRLS link, so the relay engages; silent primary drops everything on the radio, so the RRLS takes over, and turning it off tests the hand-back. The umbilical is never affected.",
        details: &[
            "Administrator only (or an operator whose command list names RadioRejectTest), with a confirmation; anyone who may send commands may stop it. Only in Startup, Idle or PreFill; it ends by itself when the flight state leaves those, after its timeout (default 10 minutes, at most 60) and on a restart (never persisted).",
            "Abort, silent primary: the silence is lifted before the Abort is sent, so it goes out on the direct link.",
            "Abort, force relay: it goes through the relay when the relay is carrying the primary's uplink (otherwise the rejection is lifted at once). The test ends when RF, FC and PB read Aborted; if they do not within 4 s the rejection is lifted and the primary returns to its direct path at once, so the remaining retries of the same Abort and the station's re-sends go direct.",
            "Shown in a banner on the primary and the RRLS (the state is in the station-state broadcast); every start and stop is logged, notified and recorded with its times in radio_reject_test.jsonl.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/radio_reject_test.rs:allowed_state",
            "backend/src/radio_reject_test.rs:note_abort",
            "backend/src/radio_reject_test.rs:tick",
            "backend/src/comms.rs:radio_test_wire",
        ],
        config_keys: &[],
    },
    Spec {
        id: "board-resync",
        title: "Resync a board",
        summary: "Resync sets one Actuator or Valve Board's state machine, phase and recovery epoch to the station's current phase. To a fill phase, Armed or (after landing) Landed no outputs move: it never commands, replays or restores valves, servos, supplies, igniter or stepper. To Startup or Idle (not in test fire) it brings the board back from any state, including Launch, without an Abort first: the board stops its own launch sequence and drives every output to its safe state (igniter and supplies off, valves safe, stepper asleep) before it changes state. To a fill phase, Armed or Landed the station refuses unless the board's outputs already read safe; to Startup or Idle the outputs need only read back valid and consistent, because the board drives them safe itself. Either way the station must not be Aborted, no tank overpressure may be latched, no operator work may be pending, and the fresh query and confirmation ticket bind the request.",
        details: &[
            "Same flow as Review recovery: PREPARE takes a fresh dedicated query and freezes the board and the phase; the typed confirmation names both (RESYNC AB TO NITROUSFILL); CONFIRM rechecks session, mode, Stop epoch and that the station is still in that phase. The board checks boot, epoch, nonce and source time and advances its epoch.",
            "Startup/Idle Resync needs AB/VB firmware that accepts it (ActuatorBoard26 1ab20ad, ValveBoard26 8ade388 or later); older firmware ignores the request and the attempt times out.",
            "It clears a board Abort only while the station is not Aborted and no tank overpressure is latched; otherwise it refuses and points to Review recovery or Reset all boards.",
            "Refused while the station is Aborted, in flight (from Launch until the station is Landed; available again once Landed), and in test fire while the station is in Startup or Idle (use Review recovery or Reset all boards there). A board left in Launch after the station returned to Idle is resynced to Idle without an Abort and without latching one. The flight computer and the metadata boards are not resynced: the FC owns its flight states, and the others already follow the published phase.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/board_recovery.rs:resync_target",
            "backend/src/board_recovery.rs:resync_work_block_reason",
            "backend/src/gse.rs:overpressure_holds_abort",
            "ActuatorBoard26/Core/Src/board_recovery_wire.c",
            "ValveBoard26/Core/Src/thread_comm.c",
        ],
        config_keys: &[],
    },
];

const PHASES: &[Spec] = &[
    Spec {
        id: "mission-phases",
        title: "Mission phases",
        summary: "The station shows one state, in six phases derived from the boards' detailed flight state: Startup until every board this mode requires has been seen, Idle, Fill (nitrogen test, fill, turbocharge and cold flow holds), Launch (Launch admission to liftoff), In flight and Landed. Rules keyed on the detailed state are unchanged.",
        details: &[
            "The detailed flight state is shown only as the phase's secondary detail, for example Fill · Nitrous fill or In flight · Coast, so the two can never disagree. When an overlay changes the phase the detail names it: Waiting for boards, GSE fill active or FC contact lost. Aborted always shows in the detail.",
            "Test-fire mode ignores the AV bay (FC, RF, PB) for Startup and have no flight: Launch covers the burn until the reset returns to Idle.",
            "HITL mode follows only the operator-assigned state; nothing changes the phase automatically.",
        ],
        modes: ALL,
        enforced_in: &["backend/src/mission_phase.rs:mission_phase"],
        config_keys: &[],
    },
    Spec {
        id: "fc-owns-landing",
        title: "FC owns landing",
        summary: "In flight changes to Landed only when the FC reports it. The one exception: once the T clock is past T+5 min, 2.5 continuous minutes without FC contact marks the phase Landed. When contact returns, the FC's reported state wins again. Before T+5 min comms loss never changes the phase.",
        details: &[
            "The fallback only changes the displayed phase; it sends nothing to any board and the detailed flight state is untouched.",
        ],
        modes: FLIGHT,
        enforced_in: &["backend/src/mission_phase.rs:fc_contact_lost_after_flight"],
        config_keys: &[],
    },
    Spec {
        id: "fc-owns-in-flight-checks",
        title: "FC owns in-flight checks",
        summary: "In-flight control is the FC's alone, because radio telemetry can drop out. The station checks the vehicle's sensors and health (gyro, barometer, GPS position, Kalman state, PB/VB battery, battery current, ox tank pressure range) on the pad only: Startup through Armed, or Aborted, with no Launch attempt on record. It checks no accelerometer threshold. The GB's battery current is checked in every phase. The FC owns its sensor plausibility and break-up abort; Abort stays an operator action.",
        details: &[
            "These checks only warn; none sends a command. A board's own GENERIC_ERROR is shown in every phase but pauses the fill only on the pad.",
        ],
        modes: FLIGHT,
        enforced_in: &[
            "backend/src/safety_task.rs:value_range_warnings",
            "backend/src/safety_task.rs:vehicle_checks_on_pad",
        ],
        config_keys: &[],
    },
];

const INTERLOCKS: &[Spec] = &[
    Spec {
        id: "key-interlock",
        title: "Key and software-button interlock",
        summary: "Sequence actions need the arming key and software buttons (key {station.key_enabled}, buttons {station.software_buttons_enabled}).",
        details: &[],
        modes: NOT_HITL,
        enforced_in: &["backend/src/gse.rs:interlock"],
        config_keys: &["station.key_enabled", "station.software_buttons_enabled"],
    },
    Spec {
        id: "hitl-interlocks",
        title: "HITL optional interlocks",
        summary: "HITL interlocks are off by default; each one turned on restores a gate normal mode always enforces.",
        details: &[
            "All-buttons enable switch ({station.hitl_button_interlock_enabled}): sequence actions need the panel enable pin.",
            "Launch interlock ({station.hitl_launch_interlock_enabled}): Launch needs the launch interlock.",
            "Plumbing retraction delay ({station.hitl_plumbing_delay_interlock_enabled}), checklists ({station.hitl_checklist_interlock_enabled}), supply interlock ({station.hitl_supply_interlock_enabled}), board-state proof ({station.hitl_board_proof_interlock_enabled}).",
        ],
        modes: HITL,
        enforced_in: &[
            "backend/src/state.rs:hitl_button_interlock_satisfied",
            "backend/src/state.rs:hitl_launch_interlock_satisfied",
        ],
        config_keys: &[
            "station.hitl_button_interlock_enabled",
            "station.hitl_launch_interlock_enabled",
            "station.hitl_plumbing_delay_interlock_enabled",
            "station.hitl_checklist_interlock_enabled",
            "station.hitl_supply_interlock_enabled",
            "station.hitl_board_proof_interlock_enabled",
        ],
    },
    Spec {
        id: "ignition-pair",
        title: "Ignition pair proof",
        summary: "Ignition commands are refused on any board Abort and, while board-state proof is enforced ({station.ignition_pair_proof_enforced}; always on outside HITL), without fresh non-Abort Actuator and Valve Board readbacks and current routes.",
        details: &[
            "A Launch is refused, with nothing sent and Launch not locked, unless those readbacks and the required boards' states stay fresh for 2 s more: its attempt is saved before they are checked again.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/ignition_pair.rs:proof_enforced",
            "backend/src/gse.rs:launch_preflight",
            "backend/src/gse.rs:admit_launch_intent",
            "backend/src/gse.rs:queue_controller_with_launch_revision",
        ],
        config_keys: &["station.ignition_pair_proof_enforced"],
    },
    Spec {
        id: "igniter-sense",
        title: "Igniter sense",
        summary: "The Actuator Board's igniter sense voltage is shown live (fresh, stale or ADC fault). It is information for the operator and does not gate Launch.",
        details: &["When an igniter fire is commanded (Igniter, Igniter sequence, Launch, or the board reporting its igniter on) and the sensed current then rises at least 1.0 A from its idle reading on two consecutive fresh samples within 16 s, the station shows one information notification \"Igniter fired: current rose to X A (estimated)\" that auto-dismisses. A fire without that rise shows nothing; it never changes sequencing, abort or firing."],
        modes: ALL,
        enforced_in: &["backend/src/igniter_sense.rs", "backend/src/igniter_fire_confirm.rs"],
        config_keys: &[],
    },
    Spec {
        id: "checklists",
        title: "Checklists and sign-off",
        summary: "When checklist enforcement is on ({station.checklist_enforcement_enabled}), every required checklist must be complete and signed off before Launch, in normal, testing and test-fire mode. The \"Nitrogen cold-flow test passed\" item completes when the nitrogen test passes (Dump or Cold flow from its top-step hold).",
        details: &[
            "Shared checklist storage must be durably ready and match the qualified definition.",
        ],
        modes: NOT_HITL,
        enforced_in: &[
            "backend/src/checklists.rs:launch_block",
            "backend/src/checklists/paired/mod.rs:qualification_allowed",
        ],
        config_keys: &["station.checklist_enforcement_enabled"],
    },
];

// Board-side automatic aborts and safe states, inventoried from firmware source
// (read-only): ActuatorBoard26 339df77, ValveBoard26 813f7e5, DAQ-Board 24aaa87,
// gateway-board26 1715cf1, RFBoard26 b4b8ceb, PowerBoard26 156826a,
// FlightComputer26 0ba9746. Citations are repo-relative file:line.
const BOARDS: &[Spec] = &[
    // AB Core/Src/safety_task.c:23,299-345; thread_comm.c:198-212; main_task.c:160-181,588-603
    // VB Core/Src/safety_thread.c:17,52-80; main_thread.c:153-172,435-443,566-584
    Spec {
        id: "board-heartbeat-abort",
        title: "Board heartbeat abort (AB, VB)",
        summary: "The Actuator and Valve Boards latch Abort by themselves after 5 s without a GS heartbeat, only between Idle and Launch and never once their launch latch is set. AB drives the igniter, supply solenoids and backup valve low and stops fill; VB closes PILOT and opens Vent and Dump. AB also aborts if no heartbeat ever arrives within 5 s of PreFill..Armed.",
        details: &[
            "The GS sees it as an ABORT packet tagged SEDS_AUTO_ABORT_V1 (heartbeat timeout) and as ABORT_LATCHED in board recovery. It is not active after Launch; there the Valve Board's post-Launch auto-vent applies instead.",
            "Cleared only by an authenticated board-recovery job (Reset all boards). The latch survives board resets (TAMP backup registers) unless backup power is lost.",
        ],
        modes: ALL,
        enforced_in: &[
            "ActuatorBoard26/Core/Src/safety_task.c:299",
            "ValveBoard26/Core/Src/safety_thread.c:52",
        ],
        config_keys: &[],
    },
    // VB Core/Inc/vent_countdown.h, Core/Src/vent_countdown.c, main_thread.c:service_vent_countdown,
    // thread_comm.c:thread_comm_post_launch_vent_effect, board_abort_latch.c (TAMP 26/27)
    Spec {
        id: "board-vb-post-launch-vent",
        title: "Valve Board auto-vent after Launch (link or continuity lost)",
        summary: "After an accepted, unaborted Launch the Valve Board holds Dump and Vent closed and never aborts on link loss. If its GS heartbeat is lost for 5 s or the launch continuity wire breaks, it counts down 150 s (from the last heartbeat, or from the break) and then, never before Launch + 60 s, closes PILOT and opens Vent and Dump exactly as its Abort safe state, without an Abort, and latches \"auto-vented\". It works with no link at all.",
        details: &[
            "The countdown runs while the link is lost OR continuity is broken. It cancels only when the GS heartbeat is back AND continuity is intact, or when an operator valve command is applied (the operator has control; with a trigger still present a new full 150 s countdown starts from that command). A trigger clearing while the other persists keeps the original deadline.",
            "The burn guard: the vent is at max(start + 150 s, Launch + 60 s), so it can never fire during the pilot window or the burn.",
            "A board reset keeps it: the launch latch and a vent marker (Launch elapsed time, vented) survive in TAMP backup registers. After a reset with no heartbeat the board holds closed and vents 150 s after boot; with the link present it holds closed. A reset after the vent does not close Vent or Dump again.",
            "Operator Stop/Abort and valve commands work as before. Abort semantics are unchanged: before Launch the heartbeat and continuity Aborts apply and there is no countdown.",
            "The board reports it as a warning on change and every 5 s; the station shows \"Link lost\" / \"Continuity broken: auto-vent in M:SS\" and \"Auto-vented\" (GET /api/gse/status auto_vent). Applies in every mode: test fire, flight and HITL run the same firmware.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/vent_countdown.c:vent_countdown_step",
            "ValveBoard26/Core/Src/main_thread.c:service_vent_countdown",
            "ValveBoard26/Core/Src/safety_thread.c:safety_check_continuity",
            "backend/src/gse/auto_vent.rs:board_warning",
        ],
        config_keys: &[],
    },
    // VB safety_thread.c:82-119; AB safety_task.c:390-405 (ADC start); AB safety_task.c:367-372 (mismatch inert)
    Spec {
        id: "board-fault-abort",
        title: "Board fault aborts (AB, VB)",
        summary: "VB latches Abort when igniter continuity is lost and AB when its safety ADC fails to start, both only between Startup and Launch. AB's ADC output-mismatch check only counts and does not abort.",
        details: &[
            "After Launch a VB continuity break never aborts; it starts the post-Launch auto-vent countdown. Reported as SEDS_AUTO_ABORT_V1 packets; cleared by Reset all boards.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/safety_thread.c:82",
            "ActuatorBoard26/Core/Src/safety_task.c:390",
        ],
        config_keys: &[],
    },
    // VB Core/Src/overpressure.c:48-134,179-204; main_thread.c:300-376; thread_comm.c:218-278; overpressure.h:14-18
    // AB Core/Src/telemetry.c Actuator command handler (CMD_OVERPRESSURE_ABORT) and Abort_handler; thread_comm.c thread_comm_request_automatic_abort
    Spec {
        id: "board-vb-overpressure",
        title: "Tank overpressure on the boards (850/950 psi)",
        summary: "On fresh samples at or above 850 psi for 250 ms the Valve Board opens Dump and Vent, tells the Actuator Board to close Nitrogen and Nitrous and sends it the overpressure abort; at or above 950 psi it also opens PILOT for 3 s, closes it and latches its own Abort. At 850 and 950 psi the Actuator Board enters its Abort safe state: Nitrogen and Nitrous closed, igniter off, fill-line retraction stopped and unpowered, all AB outputs off. Active from Startup; from Launch (launch latch, accepted launch or Launch..Recovery) neither board acts on it and the Valve Board only reports.",
        details: &[
            "The Actuator Board takes its Abort from the Valve Board's overpressure abort command (automatic ACTUATOR_COMMAND 16, sent at 850 psi) and also treats the Valve Board's tank overpressure automatic Abort report as overpressure, in Startup too. It ignores either after Launch and when stale after a board recovery.",
            "The station sends the same Actuator Board overpressure abort at its own relief and immediately at its abort pressure; its broadcast Abort still follows the 3 s main-valve window.",
            "Stale, invalid or implausible pressure (a step over 150 psi per 20 ms, then 1 s to settle) only reports, and drops trust: a reading trips only while trusted, by the same rule as the station (Tank pressure trust). An untrusted reading at 850 psi for 250 ms only closes Nitrogen and Nitrous and reports \"untrusted, not acted on\". Invalid samples go out as NaN. The Valve Board relief clears on a GS acknowledgement once a fresh sample is below 850 psi; any Abort (Valve Board or Actuator Board) needs Reset all boards.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/overpressure.c:88",
            "ValveBoard26/Core/Src/thread_comm.c:220",
            "ActuatorBoard26/Core/Src/telemetry.c:266",
            "ActuatorBoard26/Core/Src/telemetry.c:305",
            "ActuatorBoard26/Core/Src/thread_comm.c:455",
        ],
        config_keys: &[],
    },
    // AB telemetry.c:297-326 (Abort_handler), thread_comm.c:455-470 (thread_comm_request_automatic_abort); VB telemetry.c:357-373, thread_comm.c:574-589; FC telemetry.c:849-861
    Spec {
        id: "board-peer-abort",
        title: "Abort from another board (AB, VB)",
        summary: "An automatic ABORT from another board (SEDS_AUTO_ABORT_V1) is obeyed by AB and VB only before Launch, and by AB not in Startup except for the Valve Board's tank overpressure Abort. An ABORT without a recognised tag is treated as a manual Stop in every state; no firmware sends one today. The FC obeys only a manual Stop.",
        details: &[
            "The GS accepts an observed automatic abort only before Launch (gse::accept_observed_abort).",
            "Tank overpressure also reaches the AB as the automatic ACTUATOR_COMMAND 16 (from the VB at 850 psi, from the GS at 850 and 950 psi), obeyed before Launch, Startup included.",
        ],
        modes: ALL,
        enforced_in: &[
            "ActuatorBoard26/Core/Src/thread_comm.c:455",
            "ValveBoard26/Core/Src/thread_comm.c:574",
            "FlightComputer26/Core/Src/telemetry.c:849",
        ],
        config_keys: &[],
    },
    // AB board_abort_latch.c:4-42,72-86,106-120; thread_comm.c:170-192,304,610-654,1228; VB thread_comm.c:170-191,373,751,776-794
    Spec {
        id: "board-abort-latch",
        title: "Board abort latch and boot",
        summary: "AB and VB keep the abort and launch latches in backup registers, so they survive NRST, software and watchdog resets and are replayed to the outputs at boot. A network flight state of Aborted latches only before the launch latch is set.",
        details: &[
            "If backup-register access, a write or its readback fails, the board keeps only an in-RAM launch inhibit and refuses Launch; it never latches Abort for this, so it cannot act after Launch. Manual Stop still works.",
            "After an accepted, unaborted Launch, a Valve Board reset keeps Dump and Vent closed so a burning motor keeps its propellant; manual Stop and overpressure relief still open them. Run Reset all boards before each session so a stale launch latch does not hold them closed at boot.",
            "Cleared by Reset all boards (board-recovery job) or loss of backup power.",
        ],
        modes: ALL,
        enforced_in: &[
            "ActuatorBoard26/Core/Src/board_abort_latch.c:32",
            "ActuatorBoard26/Core/Src/thread_comm.c:646",
            "ValveBoard26/Core/Src/thread_comm.c:786",
        ],
        config_keys: &[],
    },
    // Core/Src/board_watchdog.c:37-42 (FC :32-37); VB main_thread.c:547-550,562; AB main_task.c:378-380,585
    Spec {
        id: "board-watchdog-reset",
        title: "Board watchdog reset and safe defaults",
        summary: "Every board resets through its independent watchdog after about 16 s without a task check-in and reports the cause in BOARD_HEALTH. After any reset VB starts with PILOT closed and Vent and Dump open, and AB and VB hold outputs safe while storage is not ready with no launch continuity.",
        details: &[
            "Reported to Launch rules: an in-flight VB reset vents the tank and an in-flight AB reset with a storage fault keeps the igniter and fill off. No abort latch is set by the reset itself.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/main_thread.c:547",
            "ActuatorBoard26/Core/Src/main_task.c:585",
        ],
        config_keys: &[],
    },
    // AB main_task.c:41-47,150,168,300-334; VB main_thread.c:26-28,214-259
    Spec {
        id: "board-igniter-safing",
        title: "Igniter and launch-sequence timing",
        summary: "AB turns the igniter on 5 s after the accepted Launch timestamp (T−5 s) and off automatically after 10 s, then holds it off for 1.5 s; VB opens PILOT 10 s after acceptance for 1.5 s. A Launch timestamp more than 5 s old or 1 s in the future is refused, and any Abort or Stop drives the igniter low.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "ActuatorBoard26/Core/Src/main_task.c:300",
            "ValveBoard26/Core/Src/main_thread.c:214",
        ],
        config_keys: &[],
    },
    // FC control_thread.c kalman_stop/kalman_reset/kalman_start; fc_recovery_owner.c fc_recovery_request_kf_stop
    Spec {
        id: "fc-kalman-commands",
        title: "FC Kalman filter stop, reset and start",
        summary: "Kalman: stop recovers from a false launch detection: the FC stops a flight evaluation no station Launch started, disarms its backup drogue timer and returns its own flight state to the pad state, so no automatic deployment can come from it. Kalman: reset clears the stopped estimator's memory. Neither changes the station's state, fill, valves or outputs, nor resets anything to Startup. Manual Deploy and Abort are unchanged.",
        details: &[
            "Stop and Reset are refused once the station's Launch was sent (a Launch attempt on the launch journal, the Launch latch or a Launch sequence command in flight) until Reset all boards clears it. The FC also refuses them for a flight a station Launch admitted, so a real flight is never stopped this way.",
            "The FC refuses Reset while the estimator runs (stop it first). Both ask for confirmation.",
            "Kalman: start exists in HITL only: the FC starts its estimator as an internal Launch does, from Postinit or Armed, without admitting a station flight; it refuses it after a reset or Stop until the station Launch starts the next flight.",
        ],
        modes: NOT_TEST_FIRE,
        enforced_in: &[
            "backend/src/fc_kalman.rs:refusal",
            "FlightComputer26/Core/Src/control_thread.c:kalman_stop",
            "FlightComputer26/Core/Src/fc_recovery_owner.c:fc_recovery_request_kf_stop",
        ],
        config_keys: &[],
    },
    // FC recovery.c:273-297,643-669,868-871; fcconfig.h:143-144
    Spec {
        id: "board-fc-sensor-abort",
        title: "FC sensor-failure abort",
        summary: "Before flight the FC enters its aborted state after 120 bad IMU or barometer samples and waits for a command. After Launch the same fault only restarts its evaluator with a tenfold limit, which can delay deployment but never aborts.",
        details: &[
            "Reported to the GS as ABORT_LATCHED in board recovery. Cleared by a Launch command or a Startup reset; the Startup reset also restores the 120-sample limit. The limits are fixed: the operator threshold commands are retired.",
        ],
        modes: FLIGHT,
        enforced_in: &["FlightComputer26/Core/Src/recovery.c:643"],
        config_keys: &[],
    },
    // FC evaluation.c:342-381,460-462; fcapi.h:366-370; recovery.c:672-701; fcconfig.h:168-174
    Spec {
        id: "board-fc-vigilant",
        title: "FC vigilant watchdog (reported)",
        summary: "Reported to Launch rules: the FC's vigilant watchdog (on by default, also forced on by GPS faults) can advance Ascent..Descent to Descent or Reefing without firing, because its pyro calls are commented out. That suppresses the drogue, and the main then refuses because the drogue did not fire.",
        details: &[
            "The GS sees only the flight-state change; the deployment notification then reads the state change, not a confirmed pulse. Not changed in this release.",
        ],
        modes: FLIGHT,
        enforced_in: &["FlightComputer26/Core/Src/evaluation.c:357"],
        config_keys: &[],
    },
    // FC fc_watchdog_recovery.c:149,194-276; fc_recovery_owner.c:36-68,121-133,319-341; deployment_pulse.c:72
    Spec {
        id: "board-fc-reset-inhibit",
        title: "FC reset in flight (reported)",
        summary: "Reported to Launch rules: after a watchdog reset in flight the FC resumes only from a valid checkpoint (same image, CRC, at most 60 s gap, no Stop). Otherwise, or if storage is not ready at resume, it blocks all pyro until a Startup reset and a new Launch. Any other reset loses the flight.",
        details: &["Shown to the GS as ABORT_LATCHED and BOARD_HEALTH reset flags."],
        modes: FLIGHT,
        enforced_in: &["FlightComputer26/Core/Src/fc_watchdog_recovery.c:222"],
        config_keys: &[],
    },
    // FC recovery.c:752-797; evaluation.c:478-487; distribution.c:864-872
    Spec {
        id: "board-fc-lost-gs",
        title: "FC lost ground station (reported)",
        summary: "After 3 s without the GS the FC marks the ground station lost. If it is in its aborted state it then sends itself a Launch signal, which resumes evaluation and can request ignition through the Valve Board. This is an automatic launch path, not an abort, and is reported for review.",
        details: &[],
        modes: FLIGHT,
        enforced_in: &["FlightComputer26/Core/Src/recovery.c:785"],
        config_keys: &[],
    },
    // DAQ/GW/RF/PB: no abort sender, handler or latch; LTC2990 telemetry only (PB ltc2990.c:318-325, GW ltc2990.c:250,270)
    Spec {
        id: "board-no-abort",
        title: "DAQ, Gateway, RF and Power Boards",
        summary: "These boards never abort or switch a rail off by themselves; only the watchdog reset applies. A Gateway outage stops GS heartbeats reaching AB and VB, which can trigger their heartbeat abort before Launch.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "PowerBoard26/Core/Src/ltc2990.c:318",
            "gateway-board26/Core/Src/ltc2990.c:250",
        ],
        config_keys: &[],
    },
];

const IGT_RULES: &[Spec] = &[
    Spec {
        id: "igt-mode-entry",
        title: "Integrated ground test mode",
        summary: "The station enters integrated ground test mode only through Settings > Station (review, then confirm), by an administrator or an operator allowed the StationMode command, and only while the station is idle. Like Normal, it is never entered while a link uses a stand-in.",
        details: &[
            "It fills and fires like a test fire (test-fire fill sequence, turbocharge, QD and overpressure handling, the test-fire CSV on recording close) and treats the AV bay like flight: FC, RF and PB are required and shown, FC warnings and refusals are raised and the estimator is expected. With mock wet dress on, the fill runs the flight steps instead.",
            "Launch goes to the FC and the Valve Board as in flight. GroundStationLaunch and the phase steps are not offered.",
        ],
        modes: IGT,
        enforced_in: &[
            "backend/src/station_mode_switch.rs:can_change",
            "backend/src/station_mode_switch.rs:station_busy",
            "backend/src/station_mode_switch.rs:normal_links_present",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-enter",
        title: "Enter ground test",
        summary: "IgtEnter is sent only in integrated ground test mode, with the station in Startup or Idle (before Armed), no Launch latched or pending, and a fresh FC status that reports ground-test support with FC phase Startup. It goes through a single-use 15 s review ticket; the caller must be signed in and allowed the IgtEnter command.",
        details: &[
            "The FC accepts it only in Startup with no Postinit or Launch request, the station heard and no admitted flight, and enters Validating with its pyro outputs dry-run.",
            "Every gate is checked again at confirm.",
        ],
        modes: IGT,
        enforced_in: &[
            "backend/src/igt.rs:gate",
            "backend/src/igt.rs:confirm",
            "FlightComputer26/Core/Src/ground_test.c:igt_command",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-live-pyro",
        title: "LIVE PYRO",
        summary: "LIVE PYRO is armed only by an administrator who types LIVE PYRO in a single-use 15 s review, while the FC reports ground test Ready and before Launch. The FC accepts IgtLivePyro only in Ready.",
        details: &[
            "Dry-run (IgtDryRun) is accepted at any time, including in flight: it only makes things safer.",
        ],
        modes: IGT,
        enforced_in: &[
            "backend/src/igt.rs:principal_allowed",
            "backend/src/igt.rs:confirm",
            "backend/src/igt.rs:gate",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-plain-path",
        title: "Ground test commands outside the review",
        summary: "The plain command path refuses IgtEnter and IgtLivePyro; it accepts IgtDryRun and IgtExit. Every Ground test command is refused, and not offered, in normal, test-fire and testing modes, and refused in HITL unless the HITL replay is on.",
        details: &[],
        modes: IGT,
        enforced_in: &[
            "backend/src/igt.rs:requires_ticket",
            "backend/src/igt.rs:command_gate",
            "backend/src/types.rs:available_in",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-launch-gate",
        title: "Integrated ground test Launch",
        summary: "Launch needs the FC routes heard and a fresh FC status reporting ground test Ready. No RF GPS fix is needed (the vehicle stays on the stand); the QD is handled as in a test fire. Every other Launch rule applies.",
        details: &[
            "Launch sends FC Launch and the Valve Board Sequence, as in flight.",
            "HITL with the HITL replay on uses the same gate: Launch takes the FC path and needs FC ground test Ready. Its QD and fill rules stay HITL's.",
        ],
        modes: Modes {
            flight: false,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/gse/operational_policy.rs:launch_route_ready",
            "backend/src/igt.rs:launch_refusal",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-replay-admission",
        title: "FC replay admission",
        summary: "The FC replays its SD-card flight only if the mode was entered from Startup before Postinit and Launch, the CSV set validated (Ready) before Launch, the vehicle was at rest at Launch acceptance (|a| within g +/- 1.5 m/s^2, every gyro axis below 15 deg/s, |baro alt| below 20 m) and no reset happened since. Otherwise it stays in Fault on real sensors.",
        details: &[
            "Launch itself is not refused by the FC: the Valve Board and Actuator Board fire, and the FC runs its normal flight logic on real stand data.",
        ],
        modes: IGT,
        enforced_in: &["FlightComputer26/Core/Src/ground_test.c:igt_launch"],
        config_keys: &[],
    },
    Spec {
        id: "igt-reset-exits",
        title: "A reset ends the ground test",
        summary: "The FC keeps its ground-test mode in RAM only: any reset or power cycle, Stop or Abort returns it to Off, and no watchdog checkpoint is written while the mode is on, so a replayed flight is never resumed.",
        details: &[],
        modes: IGT,
        enforced_in: &["FlightComputer26/Core/Src/ground_test.c:igt_stop"],
        config_keys: &[],
    },
    Spec {
        id: "igt-dry-run-default",
        title: "Dry-run by default",
        summary: "While the FC ground test mode is on and LIVE PYRO is not armed, every drogue and main pulse (including a manual Deploy or Expand) is logged and reported, but no output is driven.",
        details: &[
            "The station labels the deployment \"SIMULATED flight: drogue DRY-RUN (not fired)\" or \"SIMULATED flight: LIVE drogue fired\".",
        ],
        modes: IGT,
        enforced_in: &[
            "FlightComputer26/Core/Src/deployment_pulse.c:deployment_pulse_start",
            "backend/src/recovery_events.rs:notification_text_igt",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-image-identification",
        title: "Ground-test image identification",
        summary: "The FC's BOARD_HEALTH word 14 carries the tag 0x4F55 in bits 16..31. A ground-test FC image sets bit 7 in every report from boot; a flight image reports the tag with bits 4..15 clear. The station shows the image in the IGT status (fc_image: ground_test, flight or unknown before the first report).",
        details: &["The last image reported is kept: silence never changes it."],
        modes: ALL,
        enforced_in: &["backend/src/igt.rs:decode", "backend/src/igt.rs:observe"],
        config_keys: &[],
    },
    Spec {
        id: "igt-image-latch",
        title: "Ground-test image latches Launch closed",
        summary: "In normal (and testing) and test fire, the first FC report of a ground-test image raises a warning and latches Launch and GroundStationLaunch closed: \"FC is running a ground-test image (dry-run capable): Launch is blocked until the FC reports a flight image\".",
        details: &[
            "The latch clears only when a fresh FC BOARD_HEALTH reports a flight image. A missing or silent FC does not clear it, and it is kept across a station restart.",
            "The reason is shown on the Launch controls and returned by the command path. Test fire hides the AV bay, but the FC's BOARD_HEALTH is still read for this.",
            "A ground-test image can never be launched for real.",
        ],
        modes: Modes {
            flight: true,
            hitl: false,
            test_fire: true,
            igt: false,
        },
        enforced_in: &[
            "backend/src/igt.rs:latch_mode",
            "backend/src/igt.rs:latch_refusal",
            "backend/src/igt.rs:launch_command_refusal",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-image-no-latch",
        title: "No latch in HITL or the integrated ground test",
        summary: "In HITL (with or without the HITL replay) a ground-test image raises an informational notification only and Launch is allowed. In integrated ground test mode it is expected and shown as an indicator only.",
        details: &[],
        modes: Modes {
            flight: false,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/igt.rs:latch_mode",
            "backend/src/igt.rs:sync_image_notice",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-image-mismatch",
        title: "Flight image in a ground-test mode",
        summary: "In integrated ground test mode, or HITL with the HITL replay on, an FC reporting a flight image raises the warning \"FC is running a flight image: integrated ground test unavailable, flash the ground-test image\" as soon as it is seen; it clears when a ground-test image is reported.",
        details: &[
            "IgtEnter, LIVE PYRO and the IGT Launch gate are refused while the FC has no ground-test support.",
        ],
        modes: Modes {
            flight: false,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/igt.rs:sync_image_notice",
            "backend/src/igt.rs:gate",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-mock-wet-dress",
        title: "Mock wet dress",
        summary: "With the admin setting mock wet dress on, the integrated ground test runs the flight fill steps (the nitrogen fill step and the normally-open checks) instead of the test-fire fill sequence. The QD, Launch and test-fire CSV handling stay as in the integrated ground test.",
        details: &[],
        modes: IGT,
        enforced_in: &["backend/src/igt.rs:test_fire_fill"],
        config_keys: &[],
    },
    Spec {
        id: "igt-hitl-replay",
        title: "HITL with the ground-test replay",
        summary: "With the admin setting HITL replay on, HITL keeps its own fill side (HITL GSE path, interlocks and plant) and uses the FC's CSV replay as the flight data source: the Ground test controls, review, status, SIMULATED labels and replay recording work as in integrated ground test mode.",
        details: &[
            "Launch goes to the FC and the Valve Board and needs FC ground test Ready; GroundStationLaunch is refused while the replay is on.",
            "Advance and Rewind are refused while the FC reports Sim, because the replayed flight drives the phase; they work again once it reports Done.",
        ],
        modes: HITL,
        enforced_in: &[
            "backend/src/igt.rs:igt_active",
            "backend/src/igt.rs:launch_command_refusal",
            "backend/src/igt.rs:phase_step_refusal",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-settings",
        title: "Ground test settings",
        summary: "Mock wet dress and the HITL replay are changed only by an administrator on the primary station, and only while the station is idle: no GSE sequence, cold flow, turbocharge or Launch in progress, the station in Startup or Idle, and no Launch latched or committed. They persist with the station's data.",
        details: &[],
        modes: Modes {
            flight: false,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/igt/settings.rs:update",
            "backend/src/igt/settings.rs:change_block_reason",
        ],
        config_keys: &[],
    },
    Spec {
        id: "fc-sd-retry",
        title: "FC SD card health and Retry FC SD",
        summary: "FC BOARD_HEALTH word 6 bit 30 raises the alert \"FC SD card not mounted / not writable\" until it clears. FcSdRetry (FC byte 33) needs the FcSdRetry command permission and a fresh FC report, has a 5 s cooldown and is refused while bit 31 shows a retry already pending.",
        details: &[
            "In the ground-test image a Fault caused by the card (reason 1 or 2) returns to Validating after the retry, and the CSVs are checked again.",
        ],
        modes: Modes {
            flight: true,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/igt/fc_sd.rs:retry_gate",
            "backend/src/igt/fc_sd.rs:observe_at",
        ],
        config_keys: &[],
    },
    Spec {
        id: "fc-launch-site",
        title: "FC launch site",
        summary: "An administrator may set the FC's launch site (the centre of its ±1° GPS acceptance window, its altitude window and the replay CSV checks). The station sends it as LAUNCH_SITE when it changes, when the FC is first seen or reboots, and every 10 s until the FC's echo matches; never after Launch. With no setting nothing is sent and the FC keeps its compiled site.",
        details: &[
            "The FC applies a site only with no Launch request, Armed or earlier and no replay running, within |lat| <= 90, |lon| <= 180 and -500..9000 m; it is RAM only.",
        ],
        modes: Modes {
            flight: true,
            hitl: true,
            test_fire: false,
            igt: true,
        },
        enforced_in: &[
            "backend/src/launch_site.rs:due",
            "backend/src/launch_site.rs:update",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-vb-auto-vent",
        title: "Keep the link and continuity wire during the test",
        summary: "The Valve Board's post-Launch auto-vent does not depend on the FC flight state, so the simulated In flight/Landed has no effect on it. Losing the GS link for 5 s or breaking the continuity wire starts its countdown and vents mid-test: safe, but it ends the test.",
        details: &[],
        modes: IGT,
        enforced_in: &[
            "ValveBoard26/Core/Src/vent_countdown.c:vent_countdown_step",
            "backend/src/gse/auto_vent.rs:board_warning",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-abort",
        title: "Abort is unchanged",
        summary: "A manual Abort goes to every board as in flight. On the FC the Stop path cancels pulses and sets the ground-test mode to Off. After Launch the Valve Board needs the Abort command.",
        details: &[],
        modes: IGT,
        enforced_in: &[
            "backend/src/gse.rs:abort_safe_control",
            "FlightComputer26/Core/Src/ground_test.c:igt_stop",
        ],
        config_keys: &[],
    },
];

#[allow(clippy::type_complexity)]
const PROXIMITY: &[Spec] = &[
    Spec {
        id: "proximity-lock",
        title: "Personnel proximity lock",
        summary: "Optional, off by default; an administrator opts the station in ({proximity.enabled}). While a participating device reports that it is within {proximity.radius_m} m of the pad (the configured launch site, never the live rocket position), the station refuses new {proximity.blocked_classes} commands (409, with the device names) and disables those controls. Exempt (never gated): {proximity.exempt_commands}. With the lock on and no pad location set, distance cannot be checked: nothing is refused for proximity and the status only warns (devices near the pad are not detected; the automatic fill pause cannot trigger). Now: {proximity.live}",
        details: &[
            "Arming: Postinit, operator Advance, LIVE PYRO, Kalman start, and the automatic Fill to Armed step, which waits. Fill/pressurizing: Start fill and continue, Turbocharge, and the nitrogen pressure test and valve self-test unless exempt. Launch/ignition: Launch, GroundStationLaunch, igniter on or sequence. Manual valve opens (off by default): opening Nitrogen, Nitrous or PILOT.",
            "The exemptions are station settings (exempt_commands); the station serves the resulting gated list (blocked_commands) and the clients follow it.",
            "Never refused: Abort, Stop, Pause and Cancel fill, vent and dump in either direction, supply closes, PILOT close, igniter off, Rewind, Reset and Recover, and every FC evaluation and abort command.",
            "It applies at admission (HTTP, websocket, physical panel, the RRLS forward, the ground test LIVE PYRO confirm). A command already admitted and a sequence already running continue: nothing is actuated because someone enters range. Entering range while the vehicle may be pressurized raises a warning.",
            "Each station judges the devices that report to it. A command forwarded by an RRLS passes the RRLS's lock and then the primary's.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/proximity_lock.rs:classify",
            "backend/src/proximity_lock.rs:admission_refusal",
            "backend/src/proximity_lock.rs:project_policy",
            "backend/src/proximity_lock.rs:holds_automatic_arming",
            "backend/src/proximity_lock.rs:rrls_forward_refusal",
        ],
        config_keys: &[
            "proximity.enabled",
            "proximity.radius_m",
            "proximity.blocked_classes",
            "proximity.exempt_commands",
            "proximity.live",
        ],
    },
    Spec {
        id: "proximity-privacy",
        title: "Proximity is decided on the device",
        summary: "The device compares its own location with the pad (the station's configured launch site) and sends only in range / out of range / cannot tell, its accuracy class and a heartbeat every {proximity.heartbeat_interval_s} s. A report carrying any other field (a latitude, a distance) is refused; the station stores flags in memory only and logs names, never places.",
        details: &[
            "Hysteresis on the device: a device in range leaves only beyond the radius plus {proximity.exit_margin_m} m or its accuracy, whichever is larger. A fix whose accuracy circle reaches the radius counts as in range.",
            "A user may opt out on each device at any time; a denied location permission counts as opting out. The device then stops affecting the lock.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/proximity_lock.rs:accept_report",
            "backend/src/proximity_lock.rs:Report",
        ],
        config_keys: &["proximity.heartbeat_interval_s", "proximity.exit_margin_m"],
    },
    Spec {
        id: "proximity-stale",
        title: "Devices that stop reporting",
        summary: "A participating device with no report for {proximity.heartbeat_timeout_s} s, or one that cannot tell, is unknown. Unknown devices {proximity.stale_policy}: \"warn\" lists them prominently without blocking; \"block\" refuses like a device in range. Opted-out devices are never unknown.",
        details: &[
            "An administrator can remove a device that has left (it is listed by name). A station restart forgets every device until they report again.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/proximity_lock.rs:refresh_at",
            "backend/src/proximity_lock.rs:dismiss",
        ],
        config_keys: &["proximity.heartbeat_timeout_s", "proximity.stale_policy"],
    },
    Spec {
        id: "proximity-override",
        title: "Proximity lock override",
        summary: "Anyone with command permission may override the lock for 1–30 minutes with a reason and a confirmation (the pad team filling on purpose), or ignore one stuck or crashed device the same way. It is logged, shown on every view while active, ends early on request, and expires by itself; then the lock applies again at once.",
        details: &[],
        modes: ALL,
        enforced_in: &[
            "backend/src/proximity_lock.rs:start_override",
            "backend/src/proximity_lock.rs:end_override",
            "backend/src/proximity_lock.rs:start_ignore",
            "backend/src/proximity_lock.rs:end_ignore",
        ],
        config_keys: &[],
    },
];

const RECORDING: &[Spec] = &[
    Spec {
        id: "recording-always-on",
        title: "Recording is always on",
        summary: "The station records every row from start-up into a rolling store of up to {recording.ring_budget_mb} MB (segments of {recording.segment_mb} MB), never growing into the last {recording.reserve_free_mb} MB of free disk kept for captures and the OS; when it is full the oldest segment is deleted. There is no start, pause or stop: no operator action can turn the safety record off. Now: {recording.live}",
        details: &[
            "Each segment is a complete SQLite recording, closed cleanly when the next opens; a crash can affect only the open segment, whose journal is recovered at start-up.",
            "Reset of the live history opens a new segment; nothing already written is deleted.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/telemetry_task/rolling.rs:start",
            "backend/src/telemetry_task/rolling.rs:maintain",
            "backend/src/recording_store.rs:plan_deletions",
        ],
        config_keys: &[
            "recording.ring_budget_mb",
            "recording.segment_mb",
            "recording.reserve_free_mb",
            "recording.live",
        ],
    },
    Spec {
        id: "recording-event-captures",
        title: "Protected event captures",
        summary: "Launch (HITL runs in HITL), every abort, every station sequence run (fill, nitrogen test, valve self-test, turbocharge, cold flow, igniter sequence), the integrated ground test, DAQ DAC sweeps and operator snapshots are copied out of the rolling store, with their pre-roll and post-roll, into their own folders with a manifest. Captures are never deleted automatically.",
        details: &[
            "Launch: from {recording.launch_pre_roll_s} s before Launch until Landed, Recovery, Aborted or Idle, plus {recording.launch_post_roll_s} s.",
            "A launch with no flight state (no Flight Computer, and in HITL no station FLIGHT_STATE Launch) is captured from the countdown start instead, until the T-clock reset, an abort, or 5 minutes after T0. Recording only: the clock, launch and abort are unchanged.",
            "While a capture is pending, the rolling store keeps the segments it needs.",
            "Only an administrator can delete a capture; each deletion is logged with the name.",
            "Board SD launch files (FC and DAQ) follow the launch capture: downloaded DAQ files and any imported FC or DAQ launch file are matched by their network-UTC rows and saved unchanged in the capture's board_sd folder, with the minute before launch cut from the board's ordinary file when the station has it.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/recording_store.rs:observe_flight_state",
            "backend/src/recording_store.rs:observe_launch_clock",
            "backend/src/recording_store.rs:observe_sequence",
            "backend/src/recording_store.rs:materialize",
        ],
        config_keys: &[
            "recording.launch_pre_roll_s",
            "recording.launch_post_roll_s",
        ],
    },
    Spec {
        id: "recording-disk-space",
        title: "Low disk space",
        summary: "Below {recording.warn_free_mb} MB free the station warns. Below {recording.critical_free_mb} MB the rolling store shrinks, oldest segment first; event captures are never deleted automatically.",
        details: &[],
        modes: ALL,
        enforced_in: &["backend/src/recording_store.rs:maintain_ring"],
        config_keys: &["recording.warn_free_mb", "recording.critical_free_mb"],
    },
    Spec {
        id: "station-power",
        title: "Station power off and reboot",
        summary: "An administrator may power off or reboot the station host the app is connected to. Refused from Armed through landing (never overridable), and during a fill, a station sequence, an integrated ground test, the Aborted state or a launch capture unless the administrator explicitly forces it (logged). Captures and the current segment are closed first.",
        details: &[
            "Without the host helper installed the station reports \"not supported here\" and does nothing.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/host_power.rs:blocker",
            "backend/src/host_power.rs:admit",
            "backend/src/host_power.rs:execute",
        ],
        config_keys: &[],
    },
];

const SECTIONS: &[(&str, &str, &str, &[Spec])] = &[
    (
        "tank",
        "Tank pressure",
        "Overpressure relief and abort, overfill, and what the Valve Board does on its own.",
        TANK,
    ),
    (
        "failures",
        "When a sequence fails",
        "Which failures pause with every valve closed and which keep relieving.",
        FAILURES,
    ),
    (
        "sequences",
        "Sequences",
        "Nitrogen test hold, Cold flow or Dump, Pause/Resume/Cancel, Turbocharge and fill limits.",
        SEQUENCES,
    ),
    (
        "launch",
        "Launch",
        "What must be true before Launch, and what refuses it.",
        LAUNCH,
    ),
    (
        "stop",
        "Stop, abort and recovery",
        "Automatic abort rules, manual Stop/Abort and Reset all boards.",
        STOP,
    ),
    (
        "boards",
        "Board behaviour",
        "What each board does by itself: heartbeat and fault aborts, the abort latch, overpressure, watchdog resets and igniter timing. Entries marked reported can act after Launch.",
        BOARDS,
    ),
    (
        "phases",
        "Mission phases",
        "Startup, Idle, Fill, Launch, In flight and Landed, and who decides Landed.",
        PHASES,
    ),
    (
        "interlocks",
        "Interlocks",
        "Key, button and launch interlocks, ignition pair, igniter sense and checklists.",
        INTERLOCKS,
    ),
    (
        "recording",
        "Recording and station power",
        "Always-on rolling recording, protected event captures, the disk policy and station power off / reboot.",
        RECORDING,
    ),
    (
        "proximity",
        "Personnel proximity lock",
        "The optional lock that refuses arming and pressurizing while participating devices report people near the rocket.",
        PROXIMITY,
    ),
    (
        "igt",
        "Integrated ground test",
        "Entering the ground test, LIVE PYRO, the IGT Launch gate, the ground-test image latch, mock wet dress, the HITL replay, the launch site and FC SD retry.",
        IGT_RULES,
    ),
];
