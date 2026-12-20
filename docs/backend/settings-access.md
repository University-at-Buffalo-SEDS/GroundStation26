# Settings access

Settings > Ground Station shows an account only the settings it may change.
There is no read-only, disabled or "needs permission" copy of a setting the
account may not change, and a section left with none is not listed.
Administrators see everything.

The station decides. `GET /api/station/settings/access` (ViewData,
`backend/src/settings_access.rs`) returns:

```json
{"version": 2, "settings": [
  {"id": "fill_targets", "section": "mission", "label": "Fill targets",
   "requires": [["send_commands"]], "editable": true, "confirm": "required",
   "affects": "The mass and pressure targets the station's fill sequence stops at, for every operator."},
  {"id": "paired_settings", "section": "network", "label": "Paired settings",
   "requires": [["admin"], ["calibration_edit"], ["send_commands"]], "editable": true,
   "confirm": "required", "affects": "Which value the paired stations keep; both stations and their users change."},
  {"id": "parameter:n2o_regulator_set_psi", "section": "mission", "label": "N2O regulator set pressure",
   "requires": [["send_commands"]], "editable": true, "confirm": "required",
   "affects": "The N2O regulator pressure every user's live diagram, warnings and the station's simulator use."}
], "app_settings": ["app:account.device_name", "app:alerts.shared_dismiss_opt_out"]}
```

- `id` names the control in the UI; `parameter:<id>` is a station parameter
  ([station-parameters.md](station-parameters.md)).
- `section` is a Settings > Ground Station section key (`mission`,
  `loadcells`, `sequences`, `flight`, `weather`, `network`, `safety`, `mode`, and the
  administration categories `users`, `pairing`, `locations`,
  `sequence_access`, `physical_panel`, `power`).
- `requires` is the permission the setting's write handler enforces: any one
  inner list, with all of its needs together. Needs: `signed_in` (not
  anonymous), `send_commands`, `command:<name>` (`send_commands` and the
  command in the account's command list; an empty list allows every
  command), `calibration_view`, `calibration_edit`, `set_system_time`,
  `admin`, `simulator_settings` (signed in, with the `simulator_settings`
  permission or `send_commands`).
- `editable` is the station's answer for the calling account
  (administrators: always `true`).
- `confirm` (version 2) is `required` or `none`. `required`: the change
  alters data, calibration, recordings, predictions or anything other users
  or devices see, so the UI shows a confirmation dialog first (the setting,
  old value -> new value, `affects`; Cancel is the default and Enter/Space
  never confirm). `none`: a harmless preference applied at once. Every
  setting declares one in its definition (`Entry::confirm`,
  `station_parameters::Definition::confirm`; a missing level does not
  compile, and a test checks every served row). Every station setting is
  `required` today.
- `app_settings` lists the app-local settings (kept on the device) whose
  confirmed change the station audits; the UI's own table marks each one
  `required`, and the confirmations endpoint refuses any other `app:` id.
- `affects` is one sentence: what a change affects and who sees it.

Settings need no Actions unlock. Only actions (commands to hardware) sit
behind the Actions interlock; a setting needs only the permission in
`requires`, and the unfinished board recovery that closes operator commands
does not refuse automatic zero, the fill cutoff
loadcell, the DAQ ADC reference, a calibration save or the load-cell inputs.
The station's safety refusals stay (fill/launch active or its state unknown,
outside Startup/Idle/Landed/Recovery for the load-cell inputs, the DAQ
reference, calibration and automatic zero, zero capture or recording
running, automatic zero also during a GSE fill or the countdown, the fill
source during a fill or zero).

Fill targets (`fill_targets`) and the GSE sequences and limits (`gse_config`)
need `send_commands`. Outside a quiet ground phase they also need the Actions
unlock, enforced by the station and by the app:

- Station (`gse::quiet_ground_refusal`, called by `save_fill_targets_checked`
  and `POST /api/gse/config`): from its own local flight state and the real
  GSE work, never the published mission phase. Quiet means the phase is
  Startup, Idle or Landed, the vehicle is not aborted, and no GSE work runs
  (no sequence phase, supercharge or Cold Flow, no running fill and dump
  test, also in its closing, dump and recording phases while the engine
  is idle, no loaded propellant: the
  qualification stage is not Fill, Armed or Fire, so a misfire with the tank
  loaded stays closed). A HITL fill counts as running here although HITL
  publishes `fill_activity: false`. Outside a quiet phase the request must
  carry `"actions_unlocked": true`, else 409 with a plain reason ("A sequence
  is running: …", "The vehicle is aborted: …", "Launch or flight is under
  way: …"). The header's Actions Disabled toggle is client-side: the station
  cannot see it and trusts the flag for it. What it can see it checks: for a
  fill-target change claiming the unlock outside a quiet phase, when the
  layout's `fill_targets_require_actions_enabled` is true (or the layout is
  unreadable), the station's software buttons
  (`action_policy.software_buttons_enabled`) must be on, else 409 "The
  station's software buttons are off: …". The GSE configuration has no such
  layout setting. A `fill_targets` request that changes only `fill_source` is
  exempt (it keeps its own refusal during a fill or zero capture), and so is
  "Set as fill targets", which keeps `apogee_planner::apply_refusal`.
- App: sends `actions_unlocked: true` only while the Actions unlock is on
  (Actions Disabled off and, when the layout asks, the station's software
  buttons enabled). Outside a quiet phase, or before the station has reported
  a phase (after a websocket drop, a new epoch or a station change), Save
  needs the unlock and names the reason. It checks again after the
  confirmation, and an open confirmation closes when the phase changes.

The other station refusals are unchanged: `POST /api/gse/config` is refused
(409) while a GSE sequence or Cold Flow runs, and both saves need the
operator admission (closed by an unfinished board recovery). A save only
stores the value and tells every viewer; it sends no command and starts
nothing.

"Its state unknown" follows the approved load-cell rule: when the last Valve
Board report is no longer current, the change is refused only if that report
named an active fill/launch sequence. If the last report said no sequence
was active (or none has arrived), an unknown state does not refuse the
change; the flight-state check above still applies. Fill targets (a target
value changed) still need the operator admission; so do captures, re-zero,
paired-settings resolution, GSE configuration, plumbing drive settings and
"Set as fill targets".

## Confirmed changes (audit)

After the user confirms a `required` change and the save succeeds, the UI
posts `POST /api/station/settings/confirmations` (signed in):

```json
{"setting": "parameter:n2_regulator_set_psi", "from": "1000 psi",
 "to": "950 psi", "device": "Operator iPad"}
```

`setting` is a served id (the account must be allowed to change it, else
403) or one of the app-local ids the access list serves in `app_settings`
(settings kept on the device that the UI's own table marks `required`; any
signed-in account). Any other id, including an `app:` id not in
`app_settings`, is 400. Control characters (newlines included) become
spaces and the strings are trimmed, so a row is always one line; `setting`
at most 100 characters, the others 200 (400 otherwise); anonymous 401. Each
user may log 10 confirmations a minute; more get 429. 204 with no body. The
station writes one row to its messages (and the log): "Setting change
confirmed: <label> <from> -> <to> by <user> on <device>." Audit rows share
the database queue with flight state, calibration and the other writes but
use at most half of it: when the queue is fuller the row is only logged and
the answer is 503, so an audit row never crowds out another write. It is an
audit row only: it grants and refuses nothing.

| id | section | requires | confirm: affects |
| --- | --- | --- | --- |
| `fill_targets` | mission | `send_commands` | required: The mass and pressure targets the station's fill sequence stops at, for every operator. |
| `auto_zero` | loadcells | `send_commands` + `calibration_edit` | required: Whether the station zeroes the loadcells before fill and Launch, for every operator. |
| `kg50_input`, `kg1000_input`, `mcp_vref` | loadcells | `calibration_edit` | required: Which DAQ input the 50 kg loadcell reads; every user's mass readings and the recordings change. / Which DAQ input the 1000 kg loadcell reads; every user's thrust and mass readings and the recordings change. / The DAQ ADC reference; every load-cell reading is rescaled and the stored calibrations are converted. |
| `fill_source` | loadcells | `send_commands` | required: Which loadcell the station's fill cutoff reads, for every operator. |
| `sensor_calibration` | loadcells | `calibration_view` (opens the Calibration page) | required: Sensor calibrations; every user's readings, the fill cutoff and the recordings use them. |
| `gse_config` | sequences | `send_commands` | required: The GSE sequence steps and limits the station uses for the next fill, for every operator. |
| `plumbing_drive` | sequences | `command:RetractPlumbing` | required: How the Actuator Board drives the plumbing retraction, for every operator. |
| `apogee_planner_settings`, `fire_review` | flight | `admin` (fire review: accept/reject, no command) | required: The apogee planner's inputs; every user's predictions change. / Whether a fire is accepted into the archive that predictions and every user read. |
| `loadcell_oscillation` | flight | `admin` (`PUT /api/flight_review/recording/{id}/oscillation/settings`, `PUT .../oscillation/runs`, `DELETE .../oscillation/runs/{run}`: one recording's FFT analysis window, filter and saved custom runs; the recording is never changed) | required: The saved window, filter and custom FFT runs of a recording's load-cell FFT analysis, which every user sees and its exports carry. The recorded samples are never changed. |
| `delete_saved_data` | flight | `admin` (`POST /api/data/delete` and its preview: captures, recordings, simulator runs, fire archive records; no Actions unlock, no command) | required: Deletes saved captures, recordings, simulator runs or fire archive records for every user; they cannot be restored. |
| `apogee_planner_run`, `flight_sim` | flight | `signed_in` + `send_commands` | required: The planner's forecast and plan, shared with every user. / The station's stored flight simulations, shared with every user. |
| `los_prediction` | flight | `admin` | required: The signal loss prediction every user sees. |
| `simulator_weather_sources`, `simulator_manual_weather` | weather | `simulator_settings` (the Weather section: source toggles, provider refresh, fill-system barometer channel, the Simulator run kind, manual entry; [live-prediction.md](../live-prediction.md)) | required: Where the station's simulator takes its weather; every user's predictions change. / The manual weather the station's simulator uses; every user's predictions change. |
| `paired_settings` | network | `admin`, or `calibration_edit`, or `send_commands` | required: Which value the paired stations keep; both stations and their users change. |
| `station_clocks` | network | `set_system_time` | required: The station's clocks; every timestamp, recording and countdown follows them. |
| `proximity_participation` | safety | `signed_in` (this device's own choice) | required: Whether this device takes part in the station's proximity safety lock. |
| `proximity_settings` | safety | `admin` | required: The station's proximity safety lock for every device. |
| `station_mode` | mode | `signed_in` + `command:StationMode` | required: The station's operating mode for every user; the station may restart. |
| `firmware_sim` | mode | `admin` | required: Whether the station runs against simulated boards, for every user. |
| `users_and_permissions` | users | `admin` (accounts, roles, permissions, command lists, calibration access, sign-in, passwords) | required: Accounts and what each user may see and change. |
| `station_pairing` | pairing | `admin` (show or enter the one-time pairing code, cancel, unpair) | required: Which stations are paired and share settings. |
| `device_pairing` | pairing | `admin` (pair extra hardware such as the HTFP UI: show a code, cancel, paired devices; [device-pairing.md](../integration/device-pairing.md)) | required: Which extra hardware may send data to the station. |
| `station_locations` | locations | `admin` (stations, pad, FC launch site, manual rocket position) | required: Station, pad and rocket positions every user's map, antenna and predictions use. |
| `sequence_access` | sequence_access | `admin` | required: Who may run each sequence. |
| `physical_panel` | physical_panel | `admin` (panel assignments, press test) | required: The physical panel's buttons and what they do. |
| `station_power` | power | `admin` (reboot, power off) | required: Reboots or powers off the station for every user. |

The list describes; it grants nothing. Every write handler keeps its own
check and still refuses an unauthorised write (403). Status and explanation
blocks in a visible section (the proximity lock's status, About safety) are
shown with it; a selectable option the account may not pick inside a setting
it may change is still shown disabled with its reason.

Contract fixtures: `settings-access/viewer`, `settings-access/operator`
(command permission, `Abort` and `StationMode` allowed),
`settings-access/admin`, and `settings-access/confirmation` (the request
the UI posts after a confirmed change, 204, and a viewer's 403).
