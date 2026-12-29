# Ground support equipment sequences

Operator notifications are live events: `Notification` WebSocket messages may
show a five-second popup once. HTTP and `Notifications` WebSocket snapshots only
restore Notification Center history, including notices missed while disconnected;
they never replay popups, even for older entries carrying `persistent: true`.
The backend retains at most 200 recent notices in memory. Closing or expiring a
popup is local and preserves shared history. Warnings and errors retain their
separate persistent acknowledgement behavior.

The Actions tab keeps its original controls and contains the new **GSE sequence
actions** in the main button area. Individual valves remain in the **Manual GSE
valves** group. Ground setup (equipment scene, pressure/noise status, settings and
checklist) appears in both Dashboard/state and Mission before launch. It is removed
from Launch onward, leaving the rocket and flight/recovery information.
Do not operate hardware from this software until
qualified personnel have reviewed the plumbing, command mapping, pressure limits,
and failure behavior, and completed an isolated-gas bench test. Software commands
and board acknowledgements are not independent valve-position feedback. Mechanical
pressure regulation, relief protection and a hardware emergency stop are required.

## Configuration

`GET /api/gse/config` reads settings; `POST` or `PUT` saves them (SendCommands
permission required; outside a quiet ground phase the body must also carry
`"actions_unlocked": true`, else 409, see docs/backend/settings-access.md). `GET /api/gse/status` returns the runtime state (ViewData).
Commands use the existing authenticated WebSocket command channel and action policy.
Configuration persists in `backend/config/gse_sequence.json`, overridable with
`GS_GSE_CONFIG`. Non-HITL operation checks, pressure baseline, cold-flow evidence
and mission stage persist in the adjacent `gse_qualification.json` (`GS_GSE_QUALIFICATION`
overrides it). A restart never resumes a valve sequence, queued QD request or Fire.
HITL retains its runtime-only sequence behavior.

The GSE UI exposes nitrogen maximum pressure, pressure step (default 50 psi),
and the maximum acceptable empty-tank PT offset. The last
increment is capped at the target. Backend administrators configure
`pressure_ceiling_psi` and `grouped_panel` in the backend configuration. The two safety bounds ship unset: automatic operations are unavailable until valid
limits are supplied. Target plus zero allowance must be below the pressure ceiling.
The ceiling is a software trip threshold, not a guarantee against overshoot.
Removing those bounds from the UI does not remove their enforcement.

The **Unlock dry valve self-test** checkbox sits with the main GSE action buttons.
`POST /api/gse/self-test-confirmation` accepts/returns `{"confirmed":true}` or false,
requires command permission and `ValveSelfTest` authorization, and returns 409 during
an active sequence or when trying to unlock after nitrogen testing has started.
Confirmation is not persisted across backend restarts and is consumed by a test.
All existing PT, valve acknowledgement, interlock and sequence gates still apply.
The UI's checkbox must also be checked before its self-test button is enabled.

The ground checklist is a local, per-ground-station operator reminder, retained on
that device when switching views. It has a reset button; reset before each operation.
Checkmarks do not certify hardware state, synchronize across clients, unlock tests,
or bypass backend interlocks.

Calibration opens vent/dump, closes supplies/pilot, waits for acknowledgements, then
collects five seconds of fresh PT samples (at least ten). It records average, min,
max and maximum absolute deviation from the average. Zero is average ± that measured
deviation. Thus 0 ± 3 psi and 5 ± 2 psi are handled without a hardcoded noise floor.
The configured empty-PT allowance bounds the absolute extrema, not just the average;
the latter example requires at least 7 psi. Never enlarge this allowance to teach a
pressurized tank as empty. A PT reading alone cannot establish safe depressurization.

## Actions

### Fill source and automatic loadcell zero

Actions provides a **Fill percentage and automatic cutoff source** selector:
`kg50` (default, signed calibrated 50 kg value) or `kg1000_absolute` (absolute
calibrated 1000 kg value). The selected channel drives both fill percentage and
automatic mass cutoff. Raw and calibrated telemetry/logs retain their original
sign; absolute-value mapping is only for fill control. Changing source clears
the controller's previous mass until a fresh sample from the new source arrives.
Source changes are rejected during an active fill or zero capture.

The selector and both nitrogen/nitrous mass and pressure targets are saved in
`backend/config/fill_targets.json` (`GS_FILL_TARGETS_CONFIG` override). They restore
after restart. Files without a source field default to `kg50`.

The Actions **Automatically zero loadcells** checkbox applies to Start Fill and
HITL/Test Fire Launch. It defaults on, persists in `backend/config/auto_zero.json`
(`GS_AUTO_ZERO_CONFIG` override), and requires command plus calibration-edit
permission to change. It cannot change during fill, launch, or zero capture.
Disabled means use the saved calibration/tare without automatic capture.

- Start Fill checks the selected fill channel's last 200 samples, all received
  within five seconds, with the newest less than 250 ms old. If already stable
  within ±0.8 kg it proceeds immediately through the existing sequence gates.
- Otherwise it collects 200 **new** samples before starting fill. Resuming a
  paused fill never re-tares contents already added. Pause, Cancel, Abort, or
  another accepted manual action cancels a pending fill capture.
- Launch captures the 1000 kg channel concurrently with the existing countdown
  in HITL/test-fire, limited to its first five seconds, without an additional delay.
  Operational builds do not generate automatic GroundStation aborts after Fire
  intent/countdown begins. HITL retains its prior abort/testing behavior.
- The lowest and highest 5% of readings are excluded. The remaining 90% must
  span no more than 0.8 kg, and their mean must remain within ±0.8 kg. Larger
  offsets require inspection/manual tare, not automatic removal of actual load.
- Successful capture saves the trimmed raw mean as the tare without changing
  regression coefficients, then publishes the calibration to DAQ. Missing data,
  movement, calibration changes, or save failures do not start a new fill.

`GET /api/auto_zero` reads and `POST /api/auto_zero` saves `{"enabled":true}`.
The existing `/api/fill_targets` payload now includes `fill_source`.

### The 1000 kg cell is never the fill source of a fill

Rylan, msg194 and msg205 (question 3), 2026-12-09/10. In a vertical stand the
1000 kg cell reads about zero while the tank fills, so neither the target nor the
8.9 kg limit would act on it.

- Start fill is refused while `kg1000_absolute` is the fill source ("Start fill is
  refused while the 1000 kg cell is the fill source ..."), from every path; the
  `StartFill` control is disabled with that reason.
- The fill source cannot be switched **to** the 1000 kg cell while the tank may hold
  nitrous: Nitrous reported or commanded open, a nitrous fill session kept, the fill
  mass limit locked, or the tank pressure above 30 psi (`TRUST_ZERO_PSI`) or not
  known. `POST /api/fill_targets` answers 409 with the reason, the paired-settings
  sync refuses the change, and `GET /api/fill_targets` lists the choice disabled
  with the reason (`fill_source_choices`). Back to the 50 kg cell is always allowed.
- The 8.9 kg limit always reads the 50 kg cell itself, whatever the selection.

### Zero warning before a fill

Rylan, msg182, 2026-12-09: "the auto zero should not be done, only warn but allow
me to proceed past it". While the automatic zero before a fill above is switched
**off**, Start fill of a new fill (no nitrous fill session kept) looks at the
50 kg cell's last 3 s. When it reads more than 0.2 kg from zero (either way) or
moved by more than 0.5 kg, the `StartFill` control carries the question (action
policy `confirm`, id `fill_zero_continue`, title "Zero not confirmed", the reading
rounded to 0.1 kg and what it means for the mass in the tank, button "Continue with
this zero"). The plain press is refused with the question (409 over HTTP, a warning
on the WebSocket, ignored on the physical panel); the confirmed press always
continues. Nothing is zeroed or corrected, and no target, stop, abort or Launch
decision uses it. A resumed fill is never asked, a missing reading is the
fresh-mass refusal's case, and with the automatic zero on the station zeroes the
cell itself (or refuses the fill) and asks nothing. An RRLS forwards Start fill
without the answer; its app shows the primary's question before sending.

### Fill mass limit (8.9 kg)

Rylan, msg182 (fixed stop 8.9 kg), msg217 (lock and ignore switch) and msg439
(a hand-opened Nitrous is closed), 2026-12-09 to 2026-12-24. Code: `gse/mass_lock.rs`.

- The limit reads the **50 kg cell's own** calibrated DAQ reading, whatever the fill
  source. **Three valid readings in a row** at 8.9 kg or more lock the tank (Rylan,
  msg559: one sample must not trip it). The cell reports at 20 Hz with 0.01-0.08 kg
  of noise and single spikes or steps of up to 0.36 kg
  (docs/loadcell-investigation-2026-11.md); the two extra readings take 100 ms, which
  at the fastest fill rate the station models (0.47 kg/s, 8.5 kg in 18 s) is at most
  **0.05 kg** more nitrous before the lock. A railed, non-finite or out-of-range value
  (below -5 kg or above 60 kg) is not a reading: it counts neither toward nor against
  the trip and changes no timer; a frozen value (below) counts neither way either.
  The limit (8.9 kg) and the count (3) are fixed, not station settings: the limit was
  decided as a fixed stop (msg182). When locked the tank is **locked**: every Nitrous open is refused,
  from the app, the WebSocket, the physical panel, the RRLS and the sequences, with
  the reason "Tank is at 8.9 kg or more: Nitrous is locked until the mass drops".
  Refused: the `Nitrous` toggle when it would open, Start fill, the valve self-test
  and the fill and dump test; a sequence's own Nitrous open is not sent either.
  Never affected: Nitrous close, Nitrogen (supercharge at 8 to 8.9 kg and above),
  Dump, Vent, Cancel fill, ABORT and the overpressure protection.
- A running fill (fill setup or filling) that reaches the limit pauses with every
  valve closed ("Fill stopped at the fill mass limit of 8.9 kg: ..."), whatever its
  target and also with the automatic target cutoff switched off. It is not a
  completed fill.
- A Nitrous seen open (reported or commanded) while locked is closed by the station
  (`AutomaticNitrousClose`, the automatic supply close path) with a persistent
  notification. Review M2/M3 (2026-12-28), Rylan's rule "resend only after SEDSnet
  gave up or the board was away; stop at the ack":
  - no close while one is on its way: SEDSnet holds an actuator command, or a
    Nitrous close (the operator's, a Cancel's) waits for its report;
  - the fill pause at the limit closes Nitrous, and that is the lock's first close;
    otherwise the station's own close is the first;
  - one more close only if, since the first, SEDSnet gave up on an actuator command
    or the Nitrous report went stale (the board was away), and Nitrous still reads
    open; never a third. A delivered close is the end: a valve or limit switch that
    still reads open is for the operator to check;
  - a new lock (after a release) or the end of the ignore switch starts again.
  Nothing is sent after a Launch (automatic actions inhibited).
- The release: every reading below 8.7 kg for 3 s, with no gap between readings
  longer than 1 s, only **allows** an operator to unlock Nitrous (Rylan, msg559): Nitrous
  stays locked, nothing re-opens, until **Allow Nitrous again**
  (`POST /api/gse/fill-mass-limit/reopen`, the Nitrous permission, a confirmation,
  recorded with the operator and reading). It opens nothing. Refused (409) until the
  release holds, and while the cell is not watched (no valid reading for 2 s, or
  frozen: review M1); a reading at 8.7 kg or more, a missing, railed or out-of-range
  value, or a frozen one withdraws it (the 3 s start again). On an RRLS it is shown
  unavailable ("Allow Nitrous again on the main station."). A missing, railed,
  uncalibrated or frozen reading (the same exact value for 3 s and 10 readings) never
  releases: locked stays locked, and the status says the limit cannot be watched.
  **A fill does not start or resume while the limit cannot be watched** (review H1):
  Start fill (also queued, with a recording, or the fill and dump test's Start) and a
  fill Resume are refused, and shown disabled, with "The 8.9 kg fill mass limit cannot
  be watched (...); switch on Ignore fill mass limit to fill without it". A running
  fill (fill setup or filling) whose limit cannot be watched pauses with every valve
  closed ("Fill stopped: the 8.9 kg fill mass limit cannot be watched ..."), unless
  the ignore switch is on; that pause is the lock's close as well. Both fill pauses
  send the Nitrous close once; a close that gets no closed report is sent again only
  after its acknowledgement time (the engine's `valve_ack_timeout`), and the fill is
  not taken as paused until Nitrous reports closed. Kept as they are (review, noted):
  a valid but stale reading counts as gone after 2 s, a frozen one after 3 s and 10
  readings; the reopen and ignore routes take no server-side confirmation token (the
  app asks first); a refused automatic zero is a notification only. Known, left as
  they are: a hand-opened Nitrous (the manual toggle) while the limit cannot be
  watched is not stopped by this limit; a Nitrous close the engine sends again on its
  own is not counted in the limit's close tracking (that tracking only keeps the
  limit from sending its own close twice).
- A locked tank stays locked through a station restart (`fill_mass_lock.json` beside
  the station mode's qualification record; an unreadable file locks).
- **Ignore fill mass limit** (`POST /api/gse/fill-mass-limit/ignore`), for load cells
  that act up: a separate control with a confirmation that shows the present reading;
  the same permission as opening Nitrous; recorded (log, persistent notification)
  with the operator, time and reading. It removes only this lock, stop and close; it
  opens no valve, and every other protection stays. While on, the status carries
  `ignored_notice` "Fill mass limit ignored" for the app to show in red. It goes on
  only while the limit locks Nitrous, during a fill (a fill session exists), or while
  the limit cannot be watched (to start a fill without it); otherwise 409 "The fill
  mass limit can be ignored only while it locks Nitrous, during a fill, or while it
  cannot be watched." (`switch.available` false with `switch.unavailable_reason`). On
  an RRLS it is served unavailable ("Switch the fill mass limit on the main
  station.") and the route answers 409. It ends with Cancel fill, ABORT, the end of
  the fill (settled mass verified), any stop of a running fill (fill setup or filling
  to anything else: a pause, a fault), a change of the fill source, a station restart
  (never saved), or when switched off. Switched on only because the cell could not be
  watched (no lock, no fill session), it ends by itself once the cell is watched
  again ("Fill mass limit in force again (the 50 kg cell is watched again) ..."), also
  when the cell comes back at the limit and locks, and its confirmation says so
  instead of "for this fill"; if a fill starts first (a fill session, not a lock),
  it is that fill's switch from then on. On an RRLS the fill-start refusal while the
  limit cannot be watched leaves out the hint to switch on Ignore fill mass limit.
- **The automatic zero before a fill** stays on by default but is not taken while the
  tank may hold nitrous (Rylan, msg559): the tank PT above 30 psi
  (`overpressure::TRUST_ZERO_PSI`: the PT reads an empty tank with up to 20 psi of
  noise) or not known, Nitrous open, the fill mass limit locked, or **any fill or
  Nitrous open since the tank was last shown empty** (`filled`, kept through a restart
  in `fill_mass_lock.json`; review M3). It clears only on:
  - **a completed vent**, deliberately conservative because the Valve Board's tank
    PT floats near 0 psi when it is unplugged: the tank PT (`pressure`, not the
    Valve Board side reading) read at least 100 psi at some point after `filled` was
    set (so it is plugged in and saw the tank under pressure), then every fresh tank
    PT sample stayed at or below 30 psi for 60 s without a gap over 1 s, while Vent
    stayed reported open the whole time **and the 50 kg cell was watched and read
    within 0.5 kg of zero** (-0.5 to 0.5 kg on its kept pre-fill zero; a broken or
    open-bridge cell reads well below zero) for that same minute (Vent closing, a
    sample above 30 psi, a missing or invalid sample, a gap, or the cell unwatched,
    silent over 1 s or outside -0.5 to 0.5 kg starts the minute again). An unplugged PT fades
    to about 0 and is not told from an empty tank by the PT alone, hence the cell.
    A low sample within 5 s of one at or above 100 psi is not a vent (no vent
    empties the tank that fast; a PT that drops out does): the minute starts again
    and a fresh high reading is needed. 5 s is a conservative choice without real
    vent data; a slower fade is caught by the cell. A PT that never read high never
    clears it through a vent; that high reading is not kept through a restart;
  - **a nitrogen test the engine itself passed** in this process after `filled` was
    set (its verdict at pressure, or its dump to zero), on an empty-tank baseline at
    or below 30 psi. A pass that is only restored (Cancel fill, a mode switch, Cold
    flow, a fault clearing) is not one;
  - **the operator's reset of the operation checks** (`POST
    /api/gse/qualification/reset`), the explicit route.
  Starting or resuming a self-test or nitrogen test does not clear it, nor does Clear
  GSE abort. A valve self-test that opens Nitrous sets it; its own closing vent does
  not clear it (the tank PT never read high), the nitrogen test that follows does.
  The fill then starts on the kept zero, and a persistent notification says
  "Automatic zero before the fill not taken: <reason>. The zero is kept as it was;
  zero the 50 kg cell with the tank empty and vented."
- **The 50 kg cell's calibration does not change while the tank may hold nitrous**
  (review M1, `gse/kg50_guard.rs`): Nitrous open or opening, a fill session kept or
  any fill since the tank was last shown empty, the limit locked, or the tank pressure above 30 psi or not fresh. Refused (409,
  "The 50 kg cell's calibration cannot change while the tank may hold nitrous ...
  Zero and calibrate the 50 kg cell with the tank empty and vented."): a zero or
  span capture of `KG50`, a calibration save, thermal zero or long zero apply that
  changes how the 50 kg cell reads, a new 50 kg input, a new DAQ reference, and a
  mission-sync `calibration/*` import that changes it (that one waits quietly and
  is applied once the tank is empty). A new zero on a loaded tank would read the
  nitrous as nothing and release the lock. The pre-fill re-tare on an empty, vented
  tank (fresh pressure at or below 30 psi) goes through; the automatic zero before a
  fill keeps its own ±0.8 kg bound. The 1000 kg cell is not affected. Without a
  fresh tank pressure (no Valve Board), the 50 kg cell cannot be calibrated.
- State and texts: `fill_mass_limit` in `/api/gse/status` (docs/frontend/api.md).

| Action | Pilot | Vent | Dump | Nitrogen | Nitrous |
| --- | --- | --- | --- | --- | --- |
| Start fill (configuration first) | Closed | Open | Closed | Closed | Opens only after acknowledgements and zero PT |
| Pause fill | Closed | Closed | Closed | Closed | Closed |
| Cancel fill | Closed | Open | Open | Closed | Closed |
| Nitrogen test | Closed | Closed | Closed | Controlled | Closed |
| Self-test completion / nitrogen dump | Closed | Open | Open | Closed | Closed |

The nitrogen test calibrates zero, closes all valves, and follows saved
`nitrogen_steps`, each containing `target_psi`, `settle_ms`, and `hold_ms`.
Targets must ascend, with at most 32 steps; each wait is1–600 seconds and combined
waits are at most one hour. An empty plan preserves legacy `pressure_step_psi`
increments (50 psi by default) through `nitrogen_target_psi` (120 psi by default),
with 2 seconds settling and 5 seconds holding. The final explicit step is the
nitrogen target. Each step closes nitrogen before settling and holding. Rolling averages
filter isolated noisy samples. A drop greater than 3 psi plus the two-reading noise
envelope fails immediately; a sustained five-second mean loss greater than 3 psi
also fails (possibly inconclusive noise), never passes. This is not a certified leak
measurement. Following all holds, dump/vent open; at least a second of samples inside
the calibrated zero band is required before the passed notification and fill unlock.

Self-test requires explicit confirmation that gas supplies are isolated. It opens
one of the five valves, waits for acknowledgement, holds two seconds, then confirms
closure before moving to the next. Ignition and retraction are excluded. Confirmation
is runtime-only and consumed when a test starts. Once nitrogen testing or filling
starts, self-test stays locked. Operational builds preserve successful tests across
restarts until explicit reset; Fire consumes the cold-flow requirement. HITL keeps
its existing runtime-only test status.

An admitted manual valve command cancels pending automation and hands control to
the operator without changing any other valve. Nitrogen qualification and the
nitrous-session hazard latch survive this handoff. Existing command interlocks,
unknown-feedback rejection and fault close-only controls still apply. Incompatible
supply reports still latch a fault after handoff. Editing an effective nitrogen
plan or pressure limits revokes nitrogen and fill qualification; editing fill
precision revokes only fill qualification. Linked checklist completion is cleared
without erasing unrelated manual items. Equivalent legacy/explicit plans retain
qualification. Settings edits are inert and rejected during an active sequence.
Missing/stale PT (2 s), invalid PT, pressure ceiling, lost interlock, command transport
errors, missing acknowledgements (5 s), and step/dump timeouts (60 s) stop sequencing.
Before Fire, faults request supply closure and dump/vent opening. Operational
builds issue no automatic abort or valve correction after durable Fire intent;
this boundary also survives a service restart. Before that, an automatic abort is
sent first and recorded after: no disk delays it, and until its record is written
Launch and Fire are refused and the abort cannot be cleared. Independent board abort latches
and FC autonomous protections remain in force. Verify physical state after any
fault; a network failure can prevent all requested recovery actions.


## Operational workflow (flight launch and test fire)

The persisted mission stages are **Idle → Fill → Armed → Fire**. They are distinct
from the flight computer's ascent/recovery states; no flight-state wire values are
renumbered. HITL does not use this operational qualification policy.

1. Complete valve self-test, then the existing stepped nitrogen test. Successful
   tests complete linked checklist items automatically. The nitrogen test is the
   cold-flow evidence; no new valve pattern is introduced.
2. Start fill with fresh calibrated mass/pressure and stable fill-system routes.
   The accepted automatic mass cutoff and Armed checks use the same tolerance.
   A pressure-plateau stop below the accepted mass target does not arm the system.
3. After a mass-target stop, all valves must acknowledge closed before Armed.
   Paused Fill and Armed retain connectivity protection even if FC reports Idle.
4. Fire rechecks live conditions at dispatch. Flight mode additionally requires
   fresh rocket GPS, FC routes, and QD ACK plus five seconds settling. Test-fire
   has no AV-bay requirement. A launch request during QD settling stays queued.
5. Fire intent is saved before command dispatch. It clears cold-flow qualification
   and its linked checklist items, rejects duplicate Fire, and cannot be replayed
   by a restart. If storage fails, dispatch is refused; if dispatch is incomplete,
   the operator receives a warning and must recover explicitly.

### Locked during launch

From the accepted Launch press until the launch ends, every valve and igniter command
by hand is refused, open and close, Dump and Vent included, with "Locked during launch:
only ABORT works" (`backend/src/launch_lock.rs`). The action policy serves `Dump`,
`NormallyOpen`, `Pilot`, `Igniter`, `IgniterSequence`, `Nitrogen`, `NitrogenClose`,
`Nitrous` and `NitrousClose` with `enabled: false` and that text as `disabled_reason`.
Commands from the app, the physical panel, an RRLS and the API meet the same check; a
refused command is answered with the reason and shown as a notification. `Abort` is
never locked.

Over the same window the sequences that move valves do not start either (Rylan,
2026-12-28): `StartFill` (a recorded fill included), `ContinueFillSequence`,
`NitrogenTest`, `ValveSelfTest`, `Turbocharge`, and the fill and dump test's
`StartFillDumpTest` and `OpenDumpForTest` are served disabled and refused with "Locked
during launch: no sequence starts until the launch ends (Cancel, Pause and ABORT still
work)". A recorded fill answers "StartFill not sent: " and that text, also when the
Launch is pressed while the fill is being prepared: the station checks again right
before the fill starts. Auto cold flow (`AutoColdFlow`) is locked the same way: its
status serves `start_available: false` with that reason, and `POST
/api/gse/cold-flow/start`, a Resume of a paused cold flow and `POST
/api/gse/cold-flow/release` are refused with it (409); the start is checked again right
before the run begins. While the cold flow waits for its release, the progress envelope's
live controls carry a `release` gate (`allowed`, `reason`); during a launch it is
unavailable with that reason, the run's `cold_flow_release_allowed` is served `false` and
its message ends with "Release unavailable: " and the reason. `CancelFill`, `PauseFill`, `EndFillDumpTest`, the cold flow's
Cancel and Pause, and `Abort` stay open.

The lock holds while the press is admitted and handled, while it is held for the
loadcell zero or waits for the quick disconnect, and after the Launch was sent. It ends:

* at once with an ABORT (an operator's press, the station's own or a board's), also
  while a press is still admitted or in hand. A lock ended by an ABORT stays ended for
  that Launch: clearing the ABORT later does not bring it back; only a new Launch press
  locks again;
* when the station refuses the press (also a Launch none of whose packets the network
  took; an earlier Launch's lock then goes on as before), or a waiting Launch is
  cancelled. "Refused" here means refused by the station only: no board reports that
  it denied a Launch, so a Launch a board did not take ends by the 20 s limit below;
* when the Valve Board reports that its launch sequence has ended (a report of "not
  running" counts only after it reported the sequence running);
* when a board recovery has actually reset the Valve Board (Reset all boards, or a
  recovery of the Valve Board). A recovery without the Valve Board, such as the flight
  computer reset, one the Valve Board refused or that never reached it, a resync and an
  identity reconciliation do not end it: the Valve Board's sequence may still run.
  Reset all boards is open at Launch once the station's own work has drained and no
  ABORT or valve, actuator or flight command is still owed; the flight computer reset is
  open in every phase;
* at the latest 20 s after the Launch was sent, or after a Launch that waited for the
  quick disconnect was handed to the command worker and the worker never took it. The Valve Board ends its sequence
  11.5 s after the Launch's stamp; with its clock 1 s off and the SDK's 4.8 s of
  delivery that is 17.3 s.

After a restart with a Launch on record the station cannot tell how long ago it was:
it locks until the Valve Board reports its sequence not running, at most 20 s.

The station's own supply closes, Cancel fill, the plumbing retraction that a Launch
waits for and the Launch itself do not ask the lock. While the Valve Board reports its
sequence running, the older rule also refuses every fill-system control.

With the fill mass limit: a Start fill, Continue fill or nitrogen test the lock refuses
changes nothing, so `filled` (the tank may hold nitrous) stays as it was, either way. The
8.9 kg close of a Nitrous left open is the station's own close (sent as a `NitrousClose`
without the lock's check) and goes exactly as without the lock, and the automatic
zero's refusal does not look at the lock (`backend/src/gse/launch_lock_fill_tests.rs`).
Once the Launch is accepted, the separate rule that ends the station's automatic actions
applies to that close as before.

**Override cold-flow requirement** opens a reason dialog. The backend requires a
signed-in operator authorized for `NitrogenTest`, a passed valve self-test with a
saved empty-tank baseline, fresh pressure inside that baseline, both supply valves
confirmed closed, stable connections, interlock, and no active sequence or fault.
The operator, reason and timestamp persist as an override, never a passed test.
It can unlock fill but does not bypass pressure, mass, valve, GPS, route or QD gates.
A later successful nitrogen test replaces it with actual test evidence.

`POST /api/gse/cold-flow/override` accepts `{"reason":"reviewed procedure"}`.
`GET /api/gse/status` includes `mission_stage`, `qualification.nitrogen_override`
and `nitrogen_overridden` alongside actual `nitrogen_passed`. Reset operation
checks from Idle to begin a new cycle. Older version-1 qualification files migrate
without inventing an override or dropping valid evidence.

### Full fill and dump test

Test fire, testing and HITL offer **Fill and dump test**: the confirmed Start
closes Dump and Vent and begins the normal fill; the run holds full until the
operator presses **Open Dump and Vent** (the Cancel fill path), then records to
empty. It never arms. If it fails or is cancelled part way the station opens
Dump and Vent once (not while ABORT is latched); otherwise it sends nothing
else. Leaving the hold resets the QD state, so a later Launch needs its own
retract and settle. Start is refused while the station is armed or a launch
state is active, and without the operator's own session token. While it runs, the other GSE
sequences (self-test, nitrogen test, Supercharge, Auto Cold Flow, and a Start
fill it does not own) are refused with "Fill and dump test running". See
[fill-dump-test.md](fill-dump-test.md).

### Tank overpressure protection degraded

While the station does not trust the Valve Board tank pressure (safety catalog
`overpressure-trust`: after an invalid, stale or implausible reading, a Valve
Board sensor report, or a start above the abort pressure), a real overpressure
would only close the supplies. The station then:

- serves a persistent status row, alert condition
  `tank_overpressure_protection_degraded:VB` (severity error, source VB) in
  `GET /api/alert_conditions` and the `AlertConditions` WebSocket message, whose
  message says why. It resolves only on fresh, trusted data;
- refuses starting or resuming a nitrous fill (`StartFill`, recorded fill),
  N2 pressurisation (`NitrogenTest`, including Resume of a paused test),
  `Turbocharge` (all with that message as the refusal and as the controls'
  `disabled_reason`) and Auto cold flow (start and Resume, HTTP 409 with that
  message; `overpressure::cold_flow_refusal`; its status `reason` and the
  Resume control's reason show it before a press);
- pauses a running fill, N2 pressurisation or Supercharge once, as a failure
  pause: supplies closed first, then every valve, for Resume or Cancel.

Abort, vent, dump, supply closes, Pause and Cancel are never refused by it.
Before any tank reading has been seen (no Valve Board yet) it is not raised;
the fill prerequisites already require fresh pressure.

## Physical panel

`grouped_panel=true` maps the existing five-button cluster as below; LEDs follow the
mapped action policy. Relabel the panel before enabling this mode. Other buttons
retain their existing meanings. `grouped_panel=false` restores individual valves.

| Existing label / BCM input | Grouped action |
| --- | --- |
| Pilot / 13 | Valve self-test |
| Nitrogen / 23 | Nitrogen test |
| Nitrous / 17 | Start fill |
| Vent / 20 | Pause fill |
| Dump / 12 | Cancel fill |

## Models

![Equipment scene rendered in a standalone browser preview](gse-equipment.png)

The included unbranded GLB scene depicts nitrogen/nitrous tanks, manifold, plumbing,
launch tower and vehicle. Valve colors reflect last acknowledged state, not measured
flow. Animated `nitrogen-test`, `nitrous-fill`, and `dumping` clips indicate sequence
activity only. These illustrative models are not engineering CAD or tank-level data.
Regenerate with `(cd ui && node scripts/build_gse_models.mjs)`. The built-in
rocket has one stage and aft fins. GLB profiles and named-node animation are
used for saved telemetry replay; live Dashboard and audience views use 2D art.
See [model configuration](model-animations.md).

The equipment preview's bundled model-viewer 4.3.1 is Apache-2.0 licensed; see
the frontend's [model-viewer license](https://github.com/Rylan-Meilutis/Seds-Ground-Station-Frontend/blob/main/station_ui/vendor/model-viewer.LICENSE). Built-in uncompressed models require
no CDN. The replay renderer uses bundled Three.js (MIT).
Uploaded models using compression may need additional decoder assets.
# HITL button availability

HITL sequence requests are permitted throughout Startup, Idle, PreFill, FillTest,
NitrogenFill, NitrousFill and Armed. Launch and later (and Aborted) disable them.
This flight-state allowance does not bypass engine prerequisites: fresh telemetry,
pressure limits, nitrogen-test completion before fill, and self-test confirmation
remain required. Enabled sequence buttons are illuminated as a readiness indicator;
backend `actuated` still reports actual sequence status, not mere availability.

**Commanded vs confirmed valves.** In the action policy, `actuated` on Pilot,
NormallyOpen (vent), Dump, Nitrogen, Nitrous, Igniter and RetractPlumbing is
the position last confirmed by the owner board's `UMBILICAL_STATUS`. While a
command for one of them waits for that confirmation, `requested` carries the
commanded position (`true` = open/on/retracted); it is absent otherwise
(`state.rs`, action-policy decoration). A UI shows "pending" while `requested`
is present and differs from `actuated`.

The backend layout now includes all five GSE sequence action definitions and
adds their command IDs to prelaunch state widgets that contain manual valves.
They therefore appear both in Actions and in the embedded ground-station valve
control panels; manual commands remain available. Layout normalization is
idempotent and applies to regular, HITL, test-fire and custom layouts.
Authorization, action-policy enablement and self-test confirmation are unchanged.

HITL adds illuminated `ToggleGroundStationControl` (**Ground station control**),
default ON on backend restart. It is an authenticated command like Button
Interlock; its state is authoritative in the action policy. It controls automatic
cutoff for the one-button Start Fill, not arbitrary manual valve actions.
Regular/test-fire one-button fills always use automatic cutoff.

The cutoff uses the main fill's signed nitrous mass target. Saved
`fill_overfill_kg` defaults to 0.05 kg and is capped at 0.1 kg. At that threshold,
supplies, pilot, vent and dump are physically confirmed closed in sequence.
`fill_settle_ms` defaults to 3000 ms (1–600 seconds). After settling, a fresh stable
one-second mass window must meet `fill_tolerance_kg` (default and maximum ±0.07 kg).
An overweight result opens only the vent for an ACK-timed 100 ms pulse, closes it,
then settles again. At most 20 pulses are allowed; an underweight or unstable
result remains unqualified. Completion requires closed valve reports, never
merely transport delivery or an open vent. The old 99.5%/plateau heuristic does not
qualify this precision-fill path; the separate legacy procedure is unchanged.

Launch, plumbing retraction and the first Supercharge need a fresh nitrous mass from
`launch_mass_min_kg` to `launch_mass_max_kg` inclusive (defaults 4.0 and 9.0 kg,
compared in the target's sign). The window is absolute, not relative to the target,
and changes nothing about filling. It must be finite with 0 < minimum < maximum.
Changing it clears the fill qualification like the other fill settings. Files and
paired settings without the fields load the defaults; a config save that omits them
keeps the station's values. The fill target is not limited by the window: it stays the
automatic cutoff and hold level. A Launch or retraction refused for the mass names the
window and the mass. HITL has no operational Launch gate, so the window does not apply
there; the first Supercharge checks it in every mode.

Fresh calibrated mass and PT data are required (at most 2 seconds old). Network-UTC
capture age is retained rather than reset at receipt; repeated captures cannot
renew freshness or form a settled sample. A clock lead of at most 100 ms is clamped
to receipt time; materially future or older-than-2-second captures are excluded
from control, without removing display/history/export records. Unsynchronized
boot timestamps retain receipt compatibility. Physical valve reports use the
same source-age guard before acknowledging an automated target. Faults retain the
existing emergency supply-close and dump/vent-open policy without waiting for ACKs.
HITL Ground station control OFF disables automatic mass cutoff only; other
interlocks remain active and the operator must stop fill.

The action panel places sequence actions first and groups Igniter/Igniter Sequence
with manual valve controls. Only Valve Self-test uses the confirmation checkbox.
In HITL, sequence request buttons follow the manual-button interlock; they do not
require a successful nitrogen test, fresh PT, or configured pressure limits merely
to be clickable. This is **not** an execution bypass: the backend engine validates
all normal prerequisites before emitting any valve commands and reports a rejected
start as a notification. Regular and test-fire modes retain sequenced availability.
Missing pressure ceiling/empty-tank offset limits must still be configured by the
backend operator; clicking a button does not supply or override them.
# HITL operator recovery

The Actions tab includes two independent, confirmation-protected recovery controls:

- **Reset flight state to Idle** updates the shared, persisted flight-state network
  variable through the normal backend path. It does not reset the T-clock or
  close valves. Verify the physical system is safe before using it.
- **Reset T-clock** clears the displayed launch-clock anchor without changing
  flight state, recorded telemetry, calibration, or physical board sequences.

Normal command authorization and button interlocks still apply. These are not
  substitutes for Abort, and do not cancel a launch sequence running on a board.

## Clearing abort

The on-screen **Clear GSE abort** button is available while the shared flight
state is Aborted, in GSE actions and the State view. It has no physical-panel
mapping. It requires command permission and explicit confirmation, and refuses
an active sequence. Recovery persists and publishes Idle so reconnection uses
the replacement shared state, clears the local sequence fault and resets
operation checks. It preserves the T-clock and sends no output commands or
automatic startup valve sequence. Repeat self-test and nitrogen test before fill.

This does not clear a board-local abort latch. Clear GroundStation first, then
remove all power from affected GSE boards before reconnecting them. The updated
valve and actuator firmware retain their abort through software/watchdog/NRST
resets while continuing communication. A retained latch clears when the hardware
backup domain loses power, including any separate VBAT or USB/backfeed supply.
