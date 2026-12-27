# Mission phases

The station shows six operator phases: **Startup, Idle, Fill, Launch, In flight, Landed**.
They are a ground-station presentation. Each phase is derived from the detailed
`FlightState` byte that all seven boards share, plus a little station context. The wire
value, the firmware enums and every safety rule keyed on the detailed state are unchanged.

`backend/src/mission_phase.rs::mission_phase` is the single mapping function. A test
checks it against this table for every mode, every detailed state and every context
input.

## Mapping

| Detailed state (wire) | Flight (normal) mode | Test-fire mode | HITL mode |
|---|---|---|---|
| Startup (0) | Startup | Startup | Startup |
| Idle (1), required boards not all seen | Startup | Startup | Idle |
| Idle (1), fill activity | Fill | Fill | Idle |
| Idle (1) | Idle | Idle | Idle |
| PreFill, FillTest, NitrogenFill, NitrousFill, Armed (2-6) | Fill | Fill | Fill |
| Launch (7) | Launch, or Landed through the comms-loss fallback | Launch | Launch |
| Ascent, Coast, Apogee, Descent, Reefing (8-12) | In flight, or Landed through the comms-loss fallback | Launch | In flight |
| Landed, Recovery (13-14) | Landed | Launch | Landed |
| Aborted (15) | Idle (Startup if boards are unseen); stays In flight or Landed if that was the previous phase | same, but flight phases show as Launch | Idle, or the previous In flight/Landed |

Notes on the inputs:

- **Required boards.** These come from `AppState::board_required_for_progression`. Test-fire
  mode ignores the AV bay (FC, RF, PB).
- **Fill activity.** True while any of these hold:
  - the GSE engine is in a nitrogen-test, fill, pause or supercharge phase, including the
    nitrogen test's passed pressure hold;
  - supercharge is active;
  - a cold-flow session is active;
  - qualification is in the Fill or Armed stage, meaning propellant is loaded.

  Test-fire mode stays at detailed Idle through the whole fill, so this input is what
  shows Fill there.
- **HITL is manual-only.** The phase follows the operator-assigned detailed state, and
  board presence and GSE activity are ignored.
- **Test-fire mode has no flight.** Launch covers the launch admission and the burn.
  In flight and Landed are never shown. The operator reset returns the detailed state to
  Idle, which brings the phase back to Idle.

## One state

Phase and flight state are one concept. The operator sees one state, the phase. The
detailed flight state is shown only as the phase's secondary detail, never as a second,
separate state:

| Shown | When |
|---|---|
| `Idle`, `Launch`, `Landed`, `Startup` | the detailed state is the phase's own state |
| `Fill · Nitrous fill`, `In flight · Coast`, `Landed · Recovery` | the detailed state adds information |
| `Startup · Waiting for boards` | the required-boards overlay holds detailed Idle at Startup |
| `Fill · GSE fill active` | the fill-activity overlay shows detailed Idle as Fill |
| `Landed · FC contact lost · Descent` | the comms-loss fallback; the last FC-reported state follows |
| `Idle · Aborted`, `In flight · Aborted` | detailed Aborted always shows in the detail |
| `Launch · Coast` | test-fire builds only: flight states collapse into Launch |

`mission_phase.rs::phase_detail` builds the detail. It is pure: the overlay that made
the phase differ from the detailed state's own phase comes first, then the detailed
state's label when it differs from the phase label. Detailed Idle is left out under the
boards and fill overlays, which only apply to it. A test checks, for every input, that a
phase that differs from the detailed state's own phase always names its overlay (or is
the test-fire collapse), and that the detail never repeats the phase.

HITL builds are not marked "(manual)" any more. The phase there is the operator-assigned
detailed state's own phase, so there is nothing to disagree with; `manual_only` stays in
the payload. The HITL operator controls step the detailed state, which moves the state
through its detail (Fill · Pre-fill, Fill · Fill test, ...) and across phases.

The phase is published on WebSocket as `{"ty":"MissionPhase"}` and on `GET /api/mission_phase`.
The payload carries `phase`, `label`, `detail`, `detailed` (the detailed state it was
derived from), `mode`, `manual_only`, `aborted`, `fill_activity`, `disconnect_aborts_armed`,
`comms_loss_landed` and `since_ms`. The service refreshes the phase on every flight-state
publication as well as every 250 ms, so it does not trail the `FlightState` message.

The UI takes everything it shows from this one message. `{"ty":"FlightState"}` is still
sent for older clients and for logic keyed on the detailed state (abort and GSE gates);
a client talking to a station without `MissionPhase` derives the phase from the detailed
state alone (the HITL column above).

## Safety boundaries

- **Disconnect aborts** (a board offline for 6 s after the 12 s offline threshold) are
  armed in the **Idle** and **Fill** phases. Before this change they were armed from
  PreFill. Startup is the only pre-Launch phase without them. Two existing detailed-state
  rules still apply on top:
  - Aborted and post-Launch states are suppressed;
  - the Valve Board is exempt.

  The gate is in `safety_task.rs:liveness_abort_allowed_in_state` and
  `gse/automatic_abort.rs:claim_from_source`.
- **No automatic aborts after Launch.** From Launch admission onward (Launch, In flight,
  Landed) no automatic abort of any kind is sent. Operator Abort and Stop stay available.
  The enforcement stays keyed on the detailed state in
  `gse::automatic_abort_allowed` / `stage_allows_automatic_abort`. A Launch is admitted
  just before it is saved (`AbortOwner::admit_launch`): an automatic abort that comes up
  during the save waits for it, and goes only if the save failed.
  The Flight Computer's own report counts too (`fc_reports_post_launch`): while its last
  reported phase, received in the last 60 s, is Launch, a flight phase, Landed or Recovery,
  every automatic abort and automatic valve action is refused, even with the station in
  Startup or Idle after a restart mid-flight that lost the launch journal. This ends at
  once when the FC reports any pre-launch phase (Idle and the fill states included), when
  Launch is unlocked and at Reset all; after an unlock or Reset all an FC still reporting a
  post-launch phase holds again only once it has reported a pre-launch one.
  At station start the FC's last report in the rolling recording seeds this hold
  (`fc_phase/seed.rs`). Every FC FLIGHT_STATE is recorded as received in the
  `fc_phase_report` table, ahead of the required-boards gate and every acceptance gate
  (accepted by the station or not; an Aborted station accepts none), on each change and
  at least every 5 s. Each row carries the station wall clock, the time since boot and the
  boot id. Every segment starts with a row of this table, in every station mode (all
  modes share one ring). Rows that are not FC reports are marked (`kind`): a seeded hold
  not ended, with the FC unheard, is carried forward every 5 s (`kind` 1), so a further
  restart seeds again, also in a mode or layout without the FC where it does not count;
  each new segment starts with the FC's phase at once whenever a hold lasts or is kept
  (its last report restated, `kind` 2, or the carried phase), else with the FC's report
  of the last 5 s restated, else with an alive row (`kind` 3), and an alive row follows
  every 5 s while nothing else is written, so the recording still ran; Reset all and a
  Launch unlock that end a hold write an ended marker (`kind` 4, restated as a new
  segment opens until the FC reports a pre-launch phase), so a restart does not seed the
  ended hold again. Only the segment written last counts: the one the
  ring pointer `rolling/current-segment` names (rewritten and flushed as each segment
  opens), never chosen by a clock or a file time (a Pi without a real-time clock can start
  behind yesterday). Its rows are taken in the order written. Older segments are never
  judged: if that segment cannot be read (or the read passes 1.5 s), or there is no
  pointer while segments hold FC rows, the station cannot tell how the recording ended and
  holds fail-closed, with the notice saying so (carried forward with the value 255, so a
  further restart holds again). A pointer that cannot be replaced is removed, and so is
  the pointer when a new segment's start rows cannot be written: the next start then
  scans the ring and holds fail-closed. A pointer segment without FC rows was written by
  an earlier build (before every segment started with one): it holds fail-closed if the
  newest older segment with FC rows (by name; it supersedes the older ones) ended holding
  (its last FC row post-launch or 255, within 65 s of its end, not ended), else nothing
  is seeded. Without a pointer (the first start after the
  update that added it), or with a pointer segment without FC rows, the ring is scanned
  newest first within 15 s, stopping at the first evidence; past that it holds
  fail-closed only if a segment with the FC table was seen. This can delay station start
  by up to 15 s only in those cases, which a ring written by this build no longer has;
  otherwise the pointer segment is read in at most 1.5 s. It seeds when:
  - no ended marker is there without a pre-launch FC report after it;
  - the FC's last row there is Launch, a flight phase, Landed or Recovery;
  - it is within 65 s (the live hold plus one recording interval) of that segment's last
    row of any kind, by the host clock that stamps these rows (time since boot within one
    boot; the telemetry tables, which can carry packet or network clocks, are not read):
    the hold was active when recording stopped, a radio dropout in descent included;
  - and the stop was at most 30 min ago. In the row's boot (same boot id: a service
    restart) by time since boot, whatever the wall clock does (unset on a Pi without a
    real-time clock, or stepped by NTP or GPS). Without boot ids, by the wall clock if the
    computer has not restarted since that last row (its uptime reaches back past it).
    Otherwise (another boot, or a clock that cannot judge) the age is not judged and it
    seeds after a crash or power loss and after a clean stop or reboot mid-flight alike
    (`SEED_AFTER_CLEAN_STOP`, Rylan 2026-12-26): the FC's post-launch row at the end of
    the recording is the evidence. A build without `/proc` (no time since boot, no boot
    id) never judges the age. A recording that ends with the FC pre-launch seeds nothing.

  A seeded hold has no 60 s expiry: automatic aborts, tank overpressure relief and the
  automatic supply closes stay off even with the FC silent until the FC reports a
  pre-launch phase or Reset all boards completes (or Launch is unlocked, when a Launch is
  on record); carried rows keep it across later restarts, with no time cap (a cap would
  end a real mid-flight hold). While it lasts and the station itself is not past Launch,
  the commands that raise the tank pressure (Start fill, Fill with recording, Fill/dump
  test, Nitrogen test, Turbocharge, and starting or resuming Auto cold flow) are refused:
  "FC post-launch hold from the recording: Reset all boards first"
  (`overpressure::seeded_hold_refusal`, `overpressure::cold_flow_refusal`); Auto cold
  flow's status and Resume control show that reason before a press. A manual Nitrogen or
  Nitrous open asks for confirmation ("Overpressure relief and automatic supply closes are
  off (FC post-launch hold from the recording). Open anyway?"): the action policy serves
  the dialog with the control (`confirm`), and the station refuses an open sent without it
  (409 with the reason; the physical panel cannot confirm, so its open press is ignored
  with that reason; an RRLS does not forward the confirmation, so it shows the control
  disabled and the primary refuses a proxied open). Open or close is decided as dispatch
  decides it (an open pending, else the confirmed state, else closed), and dispatch sends
  an open during the hold only with a confirmation admitted for it in the last 10 s, so a
  toggle admitted as a close that became an open is not sent. Closes are never gated
  (`overpressure::supply_open_refusal`, `supply_open_dispatch_refusal`). The confirmation
  is admitted only after the press passed every admission gate, and the press takes it as
  it leaves the command queue, so a press dropped before dispatch, or a close of that
  supply, leaves none behind. A persistent notification says all of this. Nothing holds,
  and a seeded hold does not count, in a station mode without a Flight Computer (test
  fire, or a current layout without one: noted at the mode switch, checked again each
  second while a hold is seeded, and the hold counts again once the FC is back). The
  recording is still judged at a start in such a mode and a hold it carries is kept
  (logged, no notice): carried in the new recording until the FC reports a pre-launch
  phase, Reset all or a Launch unlock, so the next start with the FC judges the ring as
  this one would have (`Seed::NoFcInMode`). A switch at run time to a mode in which a
  kept hold counts (test fire to normal) raises its persistent notification. Reset all
  is admitted and completes with the FC absent or still reporting a flight phase
  (`board_recovery/coordinator/tests/fc_hold_reset_all.rs`). A missing ring, or one
  without FC rows, seeds nothing. The reads are bounded (1.5 s for the segment written
  last, 15 s for a ring scan), read-only (no checkpoint), and done before the safety
  and telemetry tasks start. After an ended marker the FC's next report is recorded at
  once.
  Tank overpressure protection follows the same hold for everything it would start: no
  relief, no main-valve window, no adoption of a Valve Board relief, no untrusted-reading
  closes and no relief reassert. Only a main-valve window the station already opened ends
  by the station's own record (a Launch on record, a local post-launch state, or Fire
  committed): Launch is refused while overpressure is latched, so an FC post-launch report
  during a pad window can only be a misreport, and PILOT closes as usual. If a window ends
  after launch (a Launch on record), PILOT is not closed and no Abort is sent; the operator
  is alarmed once. An automatic ABORT received from a board after launch is not acted on; the operator
  gets one warning, at most one every 30 s (`deferred_abort.rs:warn_post_launch_automatic`).
  `gse/automatic_abort.rs::no_automatic_abort_path_acts_after_launch` enumerates every
  automatic path:
  - liveness abort;
  - general fault/ADC abort;
  - overpressure abort, including the Actuator Board overpressure abort
    (`gse/overpressure_tests.rs::no_actuator_board_abort_after_launch_admission`);
  - queued automatic abort;
  - automatic supply closes;
  - dispatch filter;
  - observed automatic abort.
- **In-flight checks are the FC's.** Radio telemetry can drop out, so the station checks
  the vehicle's sensors and health (gyro, barometer, GPS position within the box around
  the launch site (docs/backend/station-positions.md), Kalman state, PB/VB
  battery voltage, battery current, ox tank pressure range) only in Startup through Armed,
  or Aborted, with no Launch attempt on record (the launch lock). It checks no
  accelerometer threshold; the GB's battery current is checked in every phase
  (`safety_task.rs:vehicle_checks_on_pad`, `value_range_warnings`). The
  FC owns its sensor plausibility and break-up abort; Abort stays an operator action.
- **Rules that stay keyed on the detailed state, unchanged:**
  - launch lock and reset (see "Launch lock" below);
  - Abort blocks Launch;
  - supercharge;
  - overpressure;
  - pause-on-failure;
  - sequence policy.

## Launch lock

- **What sets it.** Only a real Launch or Fire attempt. A failed or unfinished board reset, an
  Abort, or a T-clock reset never sets it (`launch_history.rs:launch_locked`). A journal written
  before this rule keeps any earlier inhibition as a lock until it is released.
- **Checked first.** The attempt is saved (journal, Fire intent, checklists) before anything is
  sent, and SDK admission checks the board states again afterwards. Everything that admission
  would refuse is therefore checked before the save (`gse.rs:launch_preflight`,
  `gse.rs:admit_launch_intent`): the Actuator and Valve Board proof and routes, the fresh states of
  the mode's boards, the SDK router, network time and cold flow. The proofs must stay fresh 2 s
  past the check (`ignition_pair.rs:LAUNCH_COMMIT_ALLOWANCE`) so they outlast the save. A refusal
  here sends nothing and leaves Launch unlocked. One after the save (the save stalled for longer, a
  board aborted meanwhile, or the SDK core stayed busy past its 1 s wait) sends nothing either.
- **Nothing sent: undone.** When a Launch ends with none of its packets taken by the SDK, no
  board received anything, so the station undoes exactly what the press recorded: the Fire stage
  (the qualification goes back to Armed and the nitrogen test's checklist progress is given
  back), the inhibition and launch lock, and `engine.claimed`
  (`gse/launch_undo.rs:undo_unsent_launch`). The launch journal keeps the attempt as refused and
  undone (`undone_launches`). The operator sees "Launch refused, nothing was sent; Launch is
  available again" with the reason, and can simply press Launch again; a restart right after keeps
  it undone. It is never undone once any packet was taken (a partly delivered Launch is aborted,
  a fully delivered one is published), nor after a newer Stop, Abort or reset, nor while an Abort
  is latched or the station is Aborted: the Abort wins and Launch stays locked as before. The undo
  changes no Abort latch or flight state, holds neither the dispatch gate nor the GSE lock across
  its disk writes, and a manual Abort never waits for it. If it cannot be completed (a record
  changed meanwhile, a write failed), the message says why and Launch stays locked.
- **What releases it.** Either Reset all boards, or the verified healthy-board release
  (`board_recovery.rs:try_release_launch_lock`): every board on the network has a fresh verified
  readback, taken at least 10 s after the attempt, that is not aborted, is in Startup or Idle with
  safe outputs and has no unfinished recovery; no board Abort or missed reset remains; and the
  station is in Startup or Idle. A board that is not on the network does not block it, but at
  least one board must be present. Resetting only the T-clock changes none of these inputs and
  never unlocks Launch.
- **Unfinished recovery.** While a board reset has not finished, Launch is refused with its own
  message. A board of that reset that later reads back healthy (same boot, same or newer
  recovery epoch) no longer needs recovery, so recovering only the remaining boards finishes it.

## FC owns landing

The GS follows the FC-reported state. In flight changes to Landed only when the FC reports
Landed or Recovery. There is one comms-loss fallback, in normal (flight) mode only:

- **When it triggers:** the T clock is past T+5 min and the FC has then been silent for
  2.5 continuous minutes. Silence that began before T+5 counts from T+5. The phase then
  shows Landed and the station notifies "FC contact lost for 2.5 min after T+5 min;
  marking Landed."
- **When contact returns:** the FC's reported state wins again. Descent goes back to In
  flight, and Landed stays Landed. The station notifies that contact was restored.
- **Before T+5 min:** comms loss never changes the phase.
- **Scope:** the fallback changes only the displayed phase. It sends nothing and leaves
  the detailed state alone.

Both durations are measured on the procedure clock: the explicit model clock in
firmware simulation, wall time otherwise.

## Deployment notifications

The FC reports each deployment twice:

- as an `ORDERED_MESSAGE`: "PD approx altitude: N" for the drogue and "PR approx altitude:
  N" for the main;
- as the next `FLIGHT_STATE`: Descent for the drogue and Reefing for the main.

`backend/src/recovery_events.rs` turns whichever report arrives first into one persistent
notification per deployment per launch cycle, for example "Drogue parachute deployed at
812 m (FC), 18:04:31 UTC, T+31.2 s". It is also written to the message log. A report
that comes only as a state change uses the latest received altitude. The FC firmware was
not changed.

## Flight maxima

`backend/src/flight_maxima.rs` tracks maximum altitude, speed and acceleration while the
T clock counts up. It keeps one value per source, each with its T+ time:

- **Altitude:** FC Kalman, then barometer, then GPS.
- **Speed:** FC Kalman velocity, then GS vehicle speed.
- **Acceleration:** raw accelerometer magnitude.

The FC's own "EV apogee guess" and "EV maxvel guess" messages are kept alongside these
and shown as authoritative.

The maxima are served on `GET /api/flight_maxima` and on WebSocket as `FlightMaxima`. They
are written to `backend/data/flight-maxima.json`, so they survive a restart as long as the
T+ anchor is the same. They are also recorded as `GS_FLIGHT_MAXIMA` rows at most once a
second. A T-clock reset, which Reset all boards also performs, clears them.

## Board behaviour

About safety has a Board behaviour section, inventoried from the firmware source. It
lists what each board does on its own: heartbeat and fault aborts, the abort latch,
overpressure, watchdog resets and igniter timing.

Tank overpressure before Launch puts the Actuator Board in its Abort safe state
(Nitrogen and Nitrous closed, igniter off, fill-line retraction stopped and
unpowered, all AB outputs off) at both 850 and 950 psi. The Valve Board sends the
AB the automatic overpressure-abort command (`ACTUATOR_COMMAND` 16 with the 0x80
automatic tag, byte 0x90) at its 850 psi relief, and the AB also treats the Valve
Board's tank overpressure Abort report as overpressure, in Startup too. The
station sends the same command at its own 850 psi relief and immediately at
950 psi; its broadcast Abort still follows the 3 s main-valve window. Nothing is
sent or obeyed after Launch. Recovery is Reset all boards, as for any Abort.

The inventory found these paths that could act after Launch. Status after the follow-up firmware fixes:

- **FC vigilant watchdog.** Fixed: it now corrects only to Apogee, so the normal detectors fire
  the drogue and main.
- **FC watchdog-reset recovery.** Partly fixed: automatic pyro stays inhibited after a rejected
  resume, but operator forced deploy commands are accepted (drogue before main).
- **AB/VB launch-latch and backup-domain failures.** Fixed: they keep only an in-RAM launch
  inhibit and never latch Abort.
- **VB reset defaults.** Fixed for Launch: after an accepted, unaborted Launch a reset keeps Vent
  and Dump closed; otherwise they open at boot as before.
- **FC auto-Launch.** Removed: the FC no longer sends itself a Launch on GS loss.

## Later firmware migration

1. **Extend the schema.** Add an optional `MISSION_PHASE` network variable, one byte with
   values 0-5, next to `FLIGHT_STATE` in `telemetry_config.json`, the FC's
   `config/sedsnet.json` and `sedsnet_config.h`. Leave `FLIGHT_STATE` unchanged.
2. **GS publishes the phase.** The GS publishes `MISSION_PHASE` from `mission_phase()`.
   Boards that do not know the variable ignore it.
3. **Boards consume it.** Boards move one at a time from comparisons on detailed states
   to phase comparisons, mainly the disconnect, heartbeat and abort gating and the
   Valve Board's "between Idle and Launch" rule. Each move needs its own HIL test.
4. **FC deployment event.** Add a structured `RECOVERY_EVENT` (kind, altitude, FC tick).
   Fix the FC paths that report a deployment the pulse refused: `deployment_pulse_start`
   returns void, and the `"%u"` format string in the reef path is wrong. The GS can then
   stop parsing text. The FC is at 98.6% flash, so check the size first.
5. **Retire.** Remove the GS-side derivation only after every board has switched over and
   a full flight simulation passes. Keep the detailed state for logs and the details view.
