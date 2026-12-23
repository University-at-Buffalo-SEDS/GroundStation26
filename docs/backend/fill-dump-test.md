# Full fill and dump test

A ground test of the whole nitrous inventory: fill to the nitrous target, hold
full until the operator decides, open Dump and Vent, and record until the tank
is empty. The run is saved on the station (an event capture plus a result with
plots) and the DAQ part is cut from the DAQ's ordinary SD session file.

Offered in the **Test Fire**, **Testing** and **HITL** modes only (the three
commands do not exist in the other modes and are refused there with the usual
"unknown command" answer). Not on the physical panel.

## What sends a valve command

Two operator presses, and one automatic opening when a run fails or is
cancelled part way:

1. **Fill and dump test** (`StartFillDumpTest`, with a confirmation that says
   Dump and Vent will close and the fill will begin). The station closes Vent
   and Dump, waits until both report closed (at most 10 s), then begins the
   existing station-run fill (`StartFill`, recorded, with its automatic zero,
   trim and Pause/Cancel) with the same operator's authority. If Dump and Vent
   do not both report closed in time, or the fill is refused, the test ends
   **Failed** with the reason (and Dump and Vent are opened once, below).
   Everything that can refuse the Start is checked before Dump and Vent close:
   the mode, an ABORT, a launch state (a launch countdown or flight, the
   launch journal, a vehicle armed or beyond; outside HITL also an armed
   station, i.e. the fill target milestone reached or launch qualified),
   another sequence, the fill's own admission, the `StartFill` permission and
   the operator's own session token (a Start through a proxied path has none
   and is refused with 403 before anything is sent).
2. **Open Dump and Vent** (`OpenDumpForTest`, with a confirmation), offered at
   the hold. It runs the existing **Cancel fill** path: supplies closed, Dump
   and Vent open, with Cancel's acknowledgement checks and fault relief.

3. **Failed or Cancelled** (automatic): on entering Failed, or Cancelled (End
   before any dump), the station sends Open Dump and Open Vent once through
   the normal valve path, logged with the reason (a warning in the station log
   and a notification). No repeats beyond the normal SEDSnet delivery; the
   test's own refusals never block it; while an ABORT is latched nothing is
   sent (ABORT owns the valves). A run that reached Empty already has them
   open (nothing extra); Ended (while dumping or after an ABORT) sends
   nothing. After a station restart the run is **Interrupted**: its record
   says so with the prompt "open Dump and Vent by hand", and nothing is sent
   by itself.

Everything else (states, timers, thresholds, warnings, empty detection) only
observes and records. Nothing closes Dump or Vent at the end. The fill's own
valve control (Nitrous, trim pulses) is the existing fill, unchanged.

Unchanged, at every step: ABORT and every abort path, the overpressure relief
and the "protection degraded" refusal and pause (Start is refused while
protection is degraded or the overpressure latch owns the valves), the
link-loss rules, the 4-9 kg Launch window, and the HITL warnings. Launch is
not changed. The test **never arms**: while it owns the fill, the fill's
completion records no fill target, so the Armed milestone is never reached and
the existing launch gate keeps refusing Launch (in HITL, Launch is refused
during the hold by the existing "a GSE sequence is running" rule). Nothing
records the Armed milestone while a test runs, in any state.

In HITL, after a Launch and until Reset all boards completes, Start fill and
dump test and Open Dump and Vent are on the HITL valve warning list
(`hitl_launch_reset.commands`, to-do 697): the app shows the notice and, after
the press, its alert. A warning only: the press is admitted and sent exactly
as without it ([station-modes.md](station-modes.md)).

## Other sequences while a test runs

While a test is in any non-final state (Closing, Starting fill, Filling,
Holding full, Dumping, Aborted: recording) the station refuses every GSE
sequence the test does not own, with the reason "Fill and dump test running:
other GSE sequences are refused until the test ends": Valve self-test,
Nitrogen test, Supercharge, Auto Cold Flow and the guided fill's Continue.
Start fill is refused in Closing, Dumping and Aborted: recording (after the
dump or an ABORT a fill is no longer the test's; it would complete with all
valves closed). In Starting fill, Filling and Holding full a fill is the
test's own (its start, Pause and Resume, a top-up); the operator's Start fill
button is shown disabled while the test starts its fill. The refusal is
checked at admission, in the action policy (the disabled reason) and again in
the command worker. Always available: Pause fill, Cancel fill, End test, Open
Dump and Vent, ABORT, and the manual valve controls (the operator's explicit
choice, logged).

Saving the fill targets or the GSE configuration counts a running test as
GSE work too (`gse::quiet_ground_refusal`): while it runs, such a save needs
the Actions unlock ([settings-access.md](settings-access.md)).

## States

| State | Leaves by | Notes |
| --- | --- | --- |
| Closing | Vent and Dump both report closed (fresh) -> Starting fill; 10 s -> Failed | The Start's close was sent |
| Starting fill | the fill setup begins -> Filling; refused or 60 s -> Failed | The fill is begun once |
| Filling | fill trim complete, all closed -> Holding full; Cancel -> Dumping; fill fault relief -> Dumping | Pause keeps Filling; warning at 20 min |
| Holding full | Open Dump and Vent, Cancel fill, or a manual Dump press -> Dumping; a top-up Start fill -> Filling | No timeout; never dumps by itself. Optional **fill-line disconnect**: `RetractPlumbing` is offered here (explicit press, mass in the Launch window, interlocks). It is handled by the test's own code and never touches the launch QD wait; when the test leaves the hold (any way) or ends, the station's QD state is reset, so a later Launch needs its own retract and 5 s settle exactly as before |
| Dumping | empty rule -> **Empty**; End test -> Ended | Warning at 20 min; manual valve presses allowed |
| Aborted: recording | empty rule -> Empty; End test -> Ended | Any ABORT (operator, automatic, link loss) from any state; the test sends nothing |
| Failed, Cancelled | final | Dump and Vent opened once by the station (not while ABORT is latched) |
| Empty, Ended, Timed out, Interrupted | final | Dump and Vent stay as they are (Interrupted: the record prompts to open them by hand) |

End test (`EndFillDumpTest`, sends nothing) is refused while the fill runs
(pause or cancel it first) and during Starting fill (an accepted fill
preparation would still open the supply after an End, so End waits until the
fill begins or the start fails). Before any dump it ends **Cancelled**. The
six-hour capture limit ends a run **Timed out**; a station restart ends it
**Interrupted** (never resumed). A station mode switch (which restarts the
station) is refused while a test runs. After a run fails with its fill
already begun, Start fill stays refused for 120 s ("The fill and dump test
failed while its fill was starting"), so a fill accepted before the failure
never starts late. The saved record is built outside the GSE lock (ABORT never
waits behind it).

## Empty

Empty needs, for the hold time with fresh samples (each no older than 500 ms
and no gap above 500 ms between samples):

- fill mass at or below the empty mass, in the target's sign, against the
  fill's own tare;
- tank pressure at or below the empty pressure.

Defaults 0.10 kg, 5 psi, 10 s: station parameters `fill_dump_empty_mass_kg`,
`fill_dump_empty_pressure_psi`, `fill_dump_empty_hold_s`
([station parameters](station-parameters.md)). Stale, missing or invalid
readings show "unavailable" and never count. A mass or a pressure value that
does not change at all over the whole hold is treated as a dead input and
never counts. A mass below the fault limit (station parameter
`fill_dump_fault_mass_kg`, default -0.5 kg) is a load-cell fault, never empty
(a dead cell at -3 kg with the floating VB PT near 0 psi would otherwise look
empty). A fault holds the state, nothing is sent, and the card shows the
reason (`sensor_fault`); a fresh hold starts once the readings are plausible
again. If the PT really reads a constant value at empty, End test ends the run.
Pressure at zero for 2 minutes while the mass stays above the threshold shows
"Pressure zero, mass X kg: End test?" and the operator decides.

## Recording

- **GS capture** `fill_dump_test`: 2 min before and after, 6 h maximum, from
  the accepted Start to the final state. Manifest `details.fill_dump_test_id`
  names the result. The inner `fill` capture stays.
- **DAQ**: when the capture is saved, a background job (the lead-up worker,
  `sd-downloads/DAQ/leadup/jobs.json`, `window: true`) reads the capture window
  from the DAQ's ordinary session file once SD downloads are allowed and saves
  it as `board_sd/DAQ/DAQ_FILLDUMP_<YYYYMMDD_HHMMSS>Z.CSV` in the capture. No
  DAQ firmware change; the launch clock and launch file are not used.
- **HTFP** (and other external boards): files uploaded or downloaded with
  network-UTC rows that overlap the capture window are attached to it like a
  ground-test capture (a launch or HITL capture wins an overlap).
- **Result**: `<data>/fill_dump_tests/<id>.json`, written on every state change.

## Routes

`GET /api/gse/status` adds `fill_dump_test` (`version`, `available`, `active`;
while a run exists: `id`, `state`, `state_label`, `prompt`, `warning`,
`target_kg`, `mass_now_kg`, `pressure_now_psi`, `mass_available`,
`pressure_available`, `drift_prompt`, `empty_hold_s`, `state_elapsed_s`,
`mass_frozen`, `pressure_frozen`, `sensor_fault` (the reason text, or null),
`dump_open`, `vent_open`, `times_utc_ms`, `durations_s`, `mass_kg`,
`pressure_psi`, `fill_rate_kg_s`, `dump_rate_kg_s`, `reason`, `dump_by`).

`GET /api/gse/fill-dump-tests` (ViewData): `{version, tests:[...]}`, newest
first, each a result without its series but with `preview`
(`[[t_s, mass_kg]]`, at most 60 points spread over the run, for the app's
result cards).

`GET /api/gse/fill-dump-tests/{id}` (ViewData): one result with `series`
(`[{t_s, mass_kg, pressure_psi}]`, one point per second) and `links`
(`recording_id`, `recording_url`, `capture_status`, `board_files`
`[{board, file, rows, bytes, url}]`, `daq` job status).

Result fields: `id`, `started_utc_ms`, `operator`, `dump_operator` (who
pressed Open Dump and Vent), `relief_opened` (the station opened Dump and Vent
at Failed or Cancelled), `station_mode`,
`target_kg`, `empty_rule`, `state`, `state_label`, `terminal`, `reason`,
`dump_by` (`operator`, `cancel`, `manual_dump`, `fill_fault`),
`aborted_from`, `times_utc_ms` (`closed`, `fill_started`, `full`, `dump`,
`abort`, `ended`), `durations_s` (`fill`: start of fill to full, `hold`, `dump`:
Dump open to the end, `total`), `mass_kg` (`at_fill_start`, `at_full`,
`at_dump`, `peak`, `final`), `pressure_psi` (`at_full`, `peak`, `final`),
`fill_rate_kg_s` (average, start of fill to full; `fill_rate_source`
`fill_dump_test_average`, to be replaced when the station computes a fill rate
for every capture), `dump_rate_kg_s`, `warnings`, `capture`, `daq_file`.

## Permissions

`SendCommands` plus the command names in the account's allow list. Start also
needs `StartFill` (it begins the fill with the operator's authority) and Open
Dump and Vent also needs `CancelFill` (it runs Cancel fill), each with the same
allow-list as that control. Each admitted Start or Open Dump and Vent carries
its own request's operator and token to the command worker; nothing is staged
before admission, so a refused request leaves nothing behind and two
operators never mix. Start also needs the request's own bearer token (refused
with 403 without one).
"Launch sequence only" disables Start; the proximity lock gates Start like
Start fill (Open Dump and Vent and End test are never gated).
