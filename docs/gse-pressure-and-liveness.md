# GSE pressure limits and connection status

Automatic nitrogen checkout uses the GSE nitrogen target plus **100 psi** as
its failure threshold. Nitrous filling uses the nitrous pressure target from
the fill-target settings plus **50 psi**. Nitrous pressure is captured when a
new fill starts, and retained while paused/resumed. A configured hardware
pressure ceiling can only lower either threshold. Reaching the threshold
requests supply closure and dump/vent opening; it is not a substitute for
independent hardware pressure protection.

The optional hardware ceiling is no longer required just to enable automation.
The maximum acceptable empty-tank pressure-transducer offset still must be
configured by the operator. Fresh pressure, valve confirmations, interlocks,
dry-self-test confirmation and nitrogen-test completion remain enforced.
The GSE settings panel exposes the offset and hardware ceiling. Action-panel
diagnostics show configuration errors and the last rejection reason.

Software command duplicate suppression uses monotonic elapsed time, independent
of GPS/network time corrections. Rejected duplicate clicks do not extend the
window. Different command payloads, including explicit close commands, have
separate keys, and Abort is never suppressed by this check.

Cached topology is not evidence that downstream boards remain powered. Board
status uses actual sender observations and aged discovery announcers, not
repeated reads of connection names. All seven remote boards expire using the
same liveness timeout. The graph retains known offline nodes and displays their
last-seen timestamp and age; these are not connection-session uptime values.

Tests cover target boundaries, lower hardware caps, invalid targets, stale
pressure, missing valve acknowledgements, command debounce, and expiration of
every remote board. Hardware actuation and Raspberry Pi UI validation remain
separate deployment checks.

## Nitrogen and Auto Fill regression tests

Run `cargo test -p gse_sequence` and
`GS_TEST_STATION_MODE=hitl cargo test -p groundstation_backend` (tests read the
station mode from `GS_TEST_STATION_MODE`; each mode's suite runs the tests that
mode's old build ran).
The nitrogen PT trace exercises 50, 100 and 120 psi steps: each overshoots by
4 psi, settles to target +2 psi during the two-second settling window, then
holds with small noise for five seconds. It cannot advance during that hold.
A continuing pressure decline after settling must fail without advancing.
Completion still requires dumping back to the measured empty-tank band.

Backend button tests decode the frontend command names, exercise the actual
command handler and send valve commands through two in-memory SEDSNet routers
with discovery and ordered protocol acknowledgements. Valve-state confirmations
and PT/mass readings are supplied by the test, not physical hardware. Tests
check setup commands, fill prerequisites, waiting for valve confirmations,
opening nitrous, and closing at the target mass. Frontend unit tests check the
button command names and WebSocket message payloads. These are software tests,
not browser-driven clicks or qualification of a physical pressure system.

## Operational qualification and restart

Outside HITL, checkout proceeds in this order: valve self-test, nitrogen test,
nitrous fill to the saved target, launch eligibility. Completed checks and the
measured nitrogen baseline are stored atomically in config/gse_qualification.json
(override with GS_GSE_QUALIFICATION). They survive backend and board restarts.
A corrupt or unwritable record blocks automation.

Use **Reset operation checks** in Actions to clear them deliberately. The
backend requires command permission, valve-self-test access, Startup or Idle,
and no running sequence. Resetting checks does not actuate an output or replay
a queued launch. Changing pressure-test limits after checkout requires resetting
the checks first.

Startup configuration waits for fresh pressure, the operating interlock and
two seconds of stable fill-system routes. Empty checkout closes supplies and
pilot and opens dump/vent. A previously qualified filled tank is held closed
after a service restart. Test-fire requires gateway, valve, actuator and DAQ;
it does not require the absent AV bay.

During nitrogen pressurization all other valves are closed; nitrogen closes
during settling and hold periods. Nitrous filling opens vent/nitrous and closes
pilot/dump/nitrogen. Unexpected nitrogen flow during nitrous fill, or nitrous
flow during nitrogen checkout/filled hold, latches a fault immediately on the
report rather than waiting for the five-second acknowledgement timeout.
Steady pilot/dump/vent mismatches request the intended sequence state; supply
valves are never automatically reopened from an unsolicited report.

Before Launch, connectivity loss during an operation latches an abort. Flight
launch additionally requires fresh RF rocket GPS, live FC command/return
routes and fresh closed-valve reports. Retract QD must receive a new positive
actuator acknowledgement; the five-second settling interval starts at that
acknowledgement. An early launch click queues once, blinks the T-clock and
reports the remaining wait. Live prerequisites are checked again before dispatch.

Automatic GroundStation abort/correction stops upon entry to Launch, including
countdown, as specified by the operating procedure. Manual Abort and FC's
independent recovery/watchdog behavior are unchanged. Existing ignition timing
is retained. HITL retains its existing full-testing behavior.

Software acceptance covers engine transitions and confirmations, restart
storage, prerequisite order, wrong/cached QD acknowledgements, target versus
stabilization cutoff, topology loss, cross-flow faults, steady valve correction
and the Launch boundary. It does not qualify physical valve timing, sensors,
wiring or the pressure system.

## Disconnect watch

Before Launch the station aborts by itself when a board it has heard has been
silent for longer than 12 s. The boards decide first: the Actuator Board
closes its valves at once and the Valve Board aborts after 10 s without the
station. The station's 12 s therefore come after them, and a board that comes
back in time is not aborted. From the Launch press (the Fire commitment) on,
no automatic abort is sent; the shared automatic-abort decision refuses it.

| Mode | Boards that abort when lost | From | Until |
|---|---|---|---|
| Normal | Actuator, Valve, DAQ, Gateway (required by the layout) | Idle | Launch press |
| Testing, integrated ground test | Actuator, DAQ, Gateway (Valve Board: warning only) | Idle | Launch press |
| Test Fire | Actuator, Valve, Gateway (DAQ and HTFP: the fill pauses instead) | Idle, also during a fill | Fire commitment (Launch press) |
| HITL | none | | |

The Valve Board in Normal and the Test Fire watch were approved by Rylan on
2026-12-09 (msg182 items 9 and 11). Only boards count. A client is never a
lost board: an app, viewer, streamer, stream manager, websocket or client
heartbeat that goes away never causes an automatic abort (Rylan, msg439: "one
app going down should not abort the entire rocket"). The station's own
"Ground Station" entry is not watched either.

Test Fire names the control boards it has not heard yet ("Disconnects are
not watched until heard: …"), and warns after 10 s without any telemetry.
Both are display only.

### Abort only before a launch

Rylan, 2026-12-24: "after launch and during recovery a board going down
should only warn not abort, abort should only happen pre-launch". The same
rule holds in every mode with a watch:

- **Before a launch** every board the station has heard since it started can
  be lost, however long ago it was last heard. That includes a mode switch
  (also one into Test Fire with a board silent for longer than 12 s), the end
  of a reset, and the clearing of another automatic abort: a board lost while
  the reset was open or the other abort was latched aborts once aborts can be
  claimed again. A board never heard since the station started is not
  watched.
- **From the Launch press on** a board that goes down only warns; the station
  never aborts for it. "From the Launch press on" means: Fire is committed,
  Launch is locked by the attempt (the launch journal), or the station is in
  a launch, flight, landed or recovery state
  (`gse::launch_happened`).
- **When the station is before a launch again:** when Launch is unlocked by
  the station's own existing release. That is the launch-lock release ("Launch
  unlocked: every board on the network reads back healthy in Startup or
  Idle"), which Reset all boards also reaches, or the undo of a Launch that
  reached no board ("Launch is available again"). No new marker was added.
- A board that went down after a launch stays warning-only after the release
  too, until it is heard again, so the release never brings a surprise abort.
  The station keeps a notice up naming these boards ("Board offline since
  the launch: automatic abort off until heard: …"; also while the next
  attempt is prepared, if the board is still not heard by then). The set is
  kept by the supervisor across runs and mode switches.
- A Launch that is undone because none of its packets was taken never
  counts as a launch. A board that went down while it was pending (for
  example one silent for 11 s at the press, which passes 12 s during the
  second the SDK takes to refuse it) is watched again as soon as the undo is
  recorded, so its loss aborts as it would have without the press. The watch
  tells the undo from the release by the launch journal's record of undone
  Launches (read only).

Board silence is measured on the station's monotonic clock: the time since
the board was last heard (`last_seen_instant`, written with every packet and
route observation), not the difference of two wall-clock times. A step of the
wall clock (an NTP correction, a clock set by hand) therefore never looks like
every board going silent; real silence still aborts after 12 s. With an MCU
simulation clock, model time is used as before.

The automated tests for this run in Normal, Testing and Test Fire
(`backend/src/safety_task/lost_board_tests.rs`). In the HITL and integrated
ground test suites they skip themselves; the integrated ground test runs the
same task as Testing.

### Disconnect watch after an abort

After the watch has aborted for a lost board it stops, so one abort is never
sent twice. It starts again when Reset all boards has completed or Clear GSE
abort has succeeded. A reset that failed or has not finished keeps it off.
The run that starts again leaves out the boards already offline (silent for
12 s or more) at its start until they are heard (as before the phase rule),
so clearing the abort does not repeat it at once (to-do 167). A board still
heard at that start is watched, also one that dies at that moment. This is
the one start that does not take every board heard since the station started.
A mode switch in between, also one while the abort is still latched, ends
that exception: the next run watches every board heard (Rylan, msg441:
before a launch any board going down aborts). So a board still silent after a
Clear GSE abort in the new mode aborts once more there; the run after that
abort leaves it out again, so it never loops.

### A board disconnect and an error report in the same cycle

When a lost board's disconnect abort is due, the station sends it even if
another board reports an unclassified error (GENERIC_ERROR) in the same check,
every check. The error is still shown. An unclassified error on its own pauses
an active fill on the pad and never aborts (Rylan, msg235 question 24: "the
lost-board abort always wins over an error report").

## Steady sequence availability

What the Actions view shows as available is projected from the station's
status, and a projection must not flash locked or unlocked while nothing
changes:

- Auto Cold Flow's "Start" checks that no Stop is still queued in the SEDSnet
  router. That check only tries the router core; the router worker holds the
  core for a moment on every routing pass, so a single try reported "The
  network router is busy" for one status sample many times a minute. The
  status projection (`manual_stop_state_for_status`) now asks again, yielding,
  for up to 5 ms and reports busy only if the core is still held. It never
  reports a Stop as clear without a definite answer, and a requested Stop
  locks at once. The command itself is still admitted on its own check.
- Every published action policy and the Auto Cold Flow status go through a
  rate-limited log (`policy_change_log`): `Command availability: <command>
  locked -> unlocked (reason: <old> -> <new>)`, at most one line per command
  per 10 s with a count of the changes in between. The reason names the input
  that changed (proximity, the router check, a gate).
