// Safety rule catalog entries for the boards, the integrated ground test,
// proximity and recording (included by safety_catalog.rs; SECTIONS is in
// safety_catalog_rules.rs). Keep each entry in step with the function named
// in `enforced_in`.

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
        summary: "After an accepted, unaborted Launch the Valve Board holds Dump and Vent closed and never aborts on link loss. If its GS heartbeat is lost for 5 s or the launch continuity wire breaks, a countdown starts (from the last heartbeat, or from the break). It vents 4 minutes after Launch (and at least 150 s after the countdown started), or 5 s after the station's FLIGHT_STATE Landed, whichever comes first, never before Launch + 60 s: it closes PILOT and opens Vent and Dump exactly as its Abort safe state, without an Abort, and latches \"auto-vented\". It works with no link at all.",
        details: &[
            "The countdown runs while the link is lost OR continuity is broken. It cancels only when the GS heartbeat is back AND continuity is intact, or when an operator valve command is applied (the operator has control; with a trigger still present the countdown starts again from that command, so its 150 s count from it). A trigger clearing while the other persists keeps the original deadline.",
            "Landed is the station's FLIGHT_STATE Landed as the board applied it. It counts only when the board was told it after Launch and after the countdown started (its trigger or the last operator valve command); a Landed withdrawn before its 5 s are up cancels the early vent.",
            "The countdown still needs link loss or a continuity break: with the link up and continuity intact (the vehicle on the stand) neither the 4-minute nor the Landed vent fires. In flight the umbilical continuity breaks at liftoff, so the countdown runs from then.",
            "The burn guard: the vent is at max(min(max(Launch + 4 min, start + 150 s), Landed + 5 s), Launch + 60 s), so it can never fire during the pilot window or the burn, whatever Landed says; a Landed seen at t < 55 s after Launch is delayed by 55 - t s.",
            "A board reset keeps it: the launch latch and a vent marker (Launch elapsed time, vented) survive in TAMP backup registers. After a reset with no heartbeat the board holds closed and vents at the later of 150 s after boot and 4 minutes after Launch (from the saved elapsed time), or 5 s after a Landed told after the reset; with the link present it holds closed. A reset after the vent does not close Vent or Dump again.",
            "Operator Stop/Abort and valve commands work as before. Abort semantics are unchanged: before Launch the heartbeat and continuity Aborts apply and there is no countdown.",
            "The board reports it as a warning on change and every 5 s; the station shows \"Link lost\" / \"Continuity broken: auto-vent in M:SS\" and \"Auto-vented\" (GET /api/gse/status auto_vent). Applies in every mode: test fire, flight and HITL run the same firmware.",
        ],
        modes: ALL,
        enforced_in: &[
            "ValveBoard26/Core/Src/vent_countdown.c:vent_countdown_step",
            "ValveBoard26/Core/Src/post_launch_vent_rule.c:post_launch_vent_remaining_ms",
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
    // FC estimator_thread.c watch_for_breakup; rud_detect.c rud_step; rud_detect.h RUD_NOTICE
    Spec {
        id: "board-fc-breakup-deploy-stop",
        title: "FC break-up (RUD) detector: automatic drogue/main off",
        summary: "Between Launch and Apogee the FC stops its own automatic drogue and main when the IMU (tumbling or a 5 g sideways load) and the barometer (an impossible altitude rate) both read a break-up for about 1 s; either sensor alone never trips it. Manual Deploy and Expand still work. The station shows \"Flight computer detected a breakup: automatic drogue/main off; manual Deploy still works\".",
        details: &[
            "The FC stops first, then sends one ordered message (\"EV RUD: break-up detected; automatic deployment stopped\", an existing type: no new radio traffic) once per flight; its normal BOARD_HEALTH status shows the estimator stopped. The station raises one persistent notification per launch cycle and logs it; it sends nothing and changes no state. A lost message only loses the notice: the FC's stop does not depend on the station.",
            "Cleared only by the FC's reset to Startup (Reset all boards). In an integrated ground test the notice reads \"SIMULATED flight: ...\".",
        ],
        modes: FLIGHT,
        enforced_in: &[
            "FlightComputer26/Core/Src/estimator_thread.c:watch_for_breakup",
            "backend/src/recovery_events.rs:notify_breakup",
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
            "It fills and fires like a test fire (test-fire fill sequence, supercharge, QD and overpressure handling, the test-fire CSV on recording close) and treats the AV bay like flight: FC, RF and PB are required and shown, FC warnings and refusals are raised and the estimator is expected. With mock wet dress on, the fill runs the flight steps instead.",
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
        summary: "IgtEnter is sent only in integrated ground test mode, with the station in Startup or Idle (before Armed), no Launch latched or pending, and a fresh FC status that reports ground-test support with FC phase Startup. It goes through a single-use 15 s review ticket; the caller must be an administrator allowed the IgtEnter command who types LIVE PYRO, because the ground test fires the recovery pyros. The proximity lock gates it as an arming action.",
        details: &[
            "The FC accepts it only in Startup with no Postinit or Launch request, the station heard and no admitted flight, and enters Validating; its real pyro outputs fire at the deployment events (the point of the ground test).",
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
        id: "igt-thrust-source",
        title: "Ground test driven by the stand's thrust",
        summary: "IgtThrust is sent only in integrated ground test mode (not HITL), with the IgtEnter gates, through a single-use 15 s review ticket; the caller must be an administrator allowed the IgtThrust command who types LIVE PYRO. The station then uploads the vehicle and predicted thrust curve and, after Launch, streams the stand's measured thrust at the lowest radio priority, behind Abort and every command.",
        details: &[
            "The FC accepts it only in Startup with no Postinit or Launch request, the station heard and no admitted flight; its real pyro outputs fire at the deployment events. The burn comes from the thrust stream and the rest of the flight's lateral acceleration, gyro and GPS ground track from the SD-card replay files when the card has them.",
            "A batch still missing when it is due is filled from the predicted curve, scaled to the last measured thrust; 10 batches (2 s) missing in a row switch the FC to the predicted curve for the rest of the flight.",
            "Real motion of the vehicle (a sustained real acceleration above 3 g, or a real climb above 100 m) ends the simulated flight at once: real sensors (the pyro outputs stay live).",
            "The stream stops when the FC reports the source stopped (Stop, Abort, exit or reset) or its status is older than 3 s.",
        ],
        modes: IGT,
        enforced_in: &[
            "backend/src/igt.rs:gate",
            "backend/src/igt/thrust_stream.rs:frames",
            "FlightComputer26/Core/Src/ground_test.c:igt_command",
            "FlightComputer26/Core/Src/ground_test_thrust.c:gtt_baro",
        ],
        config_keys: &[],
    },
    Spec {
        id: "igt-plain-path",
        title: "Ground test commands outside the review",
        summary: "The plain command path refuses IgtEnter and IgtThrust; it accepts IgtExit. Every Ground test command is refused, and not offered, in normal, test-fire and testing modes, and refused in HITL unless the HITL replay is on.",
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
        id: "igt-live-pyros",
        title: "A ground test fires its pyros",
        summary: "While the FC ground test mode is on, every drogue and main pulse (the replayed flight's and a manual Deploy or Expand) drives the real outputs, with the same arming checks, watchdog record and Abort as in flight. There is no dry-run: IgtLivePyro and IgtDryRun (bytes 30, 31) are retired and refused.",
        details: &[
            "The station labels the deployment \"SIMULATED flight: LIVE drogue fired\".",
            "Manual Abort is unchanged: it ends the ground test with the pulse.",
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
        summary: "In normal (and testing) and test fire, the first FC report of a ground-test image raises a warning and latches Launch and GroundStationLaunch closed: \"FC is running a ground-test image (its ground test fires the pyros): Launch is blocked until the FC reports a flight image\".",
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
            "IgtEnter, IgtThrust and the IGT Launch gate are refused while the FC has no ground-test support.",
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
        summary: "Mock wet dress and the HITL replay are changed only by an administrator on the primary station, and only while the station is idle: no GSE sequence, cold flow, supercharge or Launch in progress, the station in Startup or Idle, and no Launch latched or committed. They persist with the station's data.",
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
        summary: "The Valve Board's post-Launch auto-vent runs only while the GS link is lost or the continuity wire is broken; with both intact the simulated In flight/Landed has no effect on it. Losing the GS link for 5 s or breaking the continuity wire starts its countdown and vents mid-test (4 minutes after Launch and at least 150 s after the trigger, or 5 s after a station Landed told after the trigger, never before Launch + 60 s): safe, but it ends the test.",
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
            "Arming: Postinit, operator Advance, entering a ground test (IgtEnter, IgtThrust: its pyros live), Kalman start, and the automatic Fill to Armed step, which waits. Fill/pressurizing: Start fill and continue, Supercharge, and the nitrogen pressure test and valve self-test unless exempt. Launch/ignition: Launch, GroundStationLaunch, igniter on or sequence. Manual valve opens (off by default): opening Nitrogen, Nitrous or PILOT.",
            "The exemptions are station settings (exempt_commands); the station serves the resulting gated list (blocked_commands) and the clients follow it.",
            "Never refused: Abort, Stop, Pause and Cancel fill, vent and dump in either direction, supply closes, PILOT close, igniter off, Rewind, Reset and Recover, and every FC evaluation and abort command.",
            "It applies at admission (HTTP, websocket, physical panel, the RRLS forward, the ground test entry confirm). A command already admitted and a sequence already running continue: nothing is actuated because someone enters range. Entering range while the vehicle may be pressurized raises a warning.",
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
        summary: "A participating device with no report for {proximity.heartbeat_timeout_s} s, or one that cannot tell, is unknown. Unknown devices only warn ({proximity.stale_policy}): they are listed by name and never block arming, fill or launch, and the warning clears by itself when the device reports again. Opted-out devices are never unknown.",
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
        summary: "Launch (HITL runs in HITL), every abort, every station sequence run (fill, nitrogen test, valve self-test, supercharge, cold flow, igniter sequence), the integrated ground test, DAQ DAC sweeps and operator snapshots are copied out of the rolling store, with their pre-roll and post-roll, into their own folders with a manifest. Captures are never deleted automatically.",
        details: &[
            "Launch: from {recording.launch_pre_roll_s} s before Launch until Landed, Recovery, Aborted or Idle, plus {recording.launch_post_roll_s} s.",
            "A launch with no flight state (no Flight Computer, and in HITL no station FLIGHT_STATE Launch) is captured from the countdown start instead, until the T-clock reset, an abort, or 5 minutes after T0. Recording only: the clock, launch and abort are unchanged.",
            "A HITL run is captured from the accepted Launch press at once, with the same pre-roll; the countdown, T+ and any flight state join that capture, which then ends as a countdown-opened one does (or when the launch is reset before any countdown). Recording only.",
            "While a capture is pending, the rolling store keeps the segments it needs.",
            "Only an administrator can delete a capture; each deletion is logged with the name.",
            "Board SD launch files (FC and DAQ) follow the launch capture: downloaded DAQ files and any imported FC or DAQ launch file are matched by their network-UTC rows and saved unchanged in the capture's board_sd folder, with the minute before launch cut from the board's ordinary file when the station has it.",
        ],
        modes: ALL,
        enforced_in: &[
            "backend/src/recording_store.rs:observe_flight_state",
            "backend/src/recording_store.rs:observe_launch_clock",
            "backend/src/recording_store.rs:observe_launch_press",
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
