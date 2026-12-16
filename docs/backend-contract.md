# Backend contract

## Motor provider and grain

Full description: [motor-provider.md](motor-provider.md).

- `GET /api/station/simulator` (public, read-only, `no-store`):
  `{provider, inactive_reason, label, program_version, api_version,
  capabilities, motor_provider: {provider, label, reason, program_version,
  api_version}}`. `provider` is the app's one sidebar entry: `flightforge`
  only when the station serves FlightForge's own pages (`capabilities`
  lists `worker_rpc`, the worker protocol the FlightForge page uses), else
  `station` (the built-in Simulator); the app never shows both.
  `inactive_reason` says why the other entry is not shown, or is null when
  there is nothing to say (the built-in Simulator). This station
  does not serve `worker_rpc` yet, so it answers `station` even with
  FlightForge installed. `motor_provider.provider` (`flightforge` or
  `built-in`) is who predicts the burns, with the `reason`. With FlightForge
  not installed, `motor_provider.reason` is null: nothing asked for it, so
  the app shows no warning, alert or status about FlightForge. Installed but
  unusable, `reason` is its one status ("FlightForge is installed but not
  usable: ..."), shown on the motor prediction card, never as an alert.
  Older stations omit the route (404 or the web shell): treat as `station`.
  Reasons never hold absolute paths.
- `GET /api/station/motor-prediction` (ViewData) and `PUT` (SendCommands,
  `{expected_revision, values: {id: string|null}}`): the provider and a
  generic list of `select` settings (`motor_grain`, and `flightforge_motor`
  with FlightForge), each `{id, label, section, group, type, options: [{value,
  label, disabled, reason}], value, default, configured, help,
  edit_permission, editable, updated_at_ms, updated_by}`, plus `setup`
  `{provider, provider_label, motor: {name, sha256}, grain, grain_source,
  refusal}`: what a prediction uses now. The pre-fire checklist shows
  `setup.grain` read-only; it is set only on this card. Both ids are in
  `/api/station/settings/access`.
- Burn reports: `predicted` adds `provider`, `provider_label`, `motor_file:
  {name, sha256}` and `grain_source` (`record`, `setting`,
  `motor_file_default`); the report adds `predicted_unavailable` (why there is
  no prediction) and `motor_setup` (the capture's stamp); a prediction made
  with another provider, motor file version or grain than the stamp has the
  warning flag `motor_setup_mismatch`.
- Live prediction: the motor prediction block adds `provider_burn`
  `{key, predicted, reason, computed_ms, computing}` and `motor_setup`.
- Captures: `details.motor_setup` holds the setup at the capture's start.

## Fire archive and the planner's fires

Full description: [apogee-planner.md](apogee-planner.md) sections 2 and 9.

- `GET /api/fire_archive` (ViewData): `{fires: [...]}` newest first. Each
  record: `id`, `label` (plain: "Test fire" or "Simulated burn", or an
  operator's own; never a date or a mode name), `ignition_ms` (epoch ms in
  network time, the clock of `GET /api/network_time`; null when unknown:
  show `date`), `date` (UTC day, for older clients), `source`,
  `burn_detected`, `simulated`, `in_fit`, `review: {status:
  pending|accepted|rejected, reason, reviewed_by, reviewed_ms,
  exclude_from_fit, notes}`, the measured values and `quality_flags`. A
  record with `burn_detected: false` is rejected by the station
  (`reviewed_by: "station"`, `reason: "no burn detected"`). Fires recorded
  in HITL mode on real hardware are test fires (`simulated: false`); only
  simulated firmware or the flight sim make a record simulated.
- `POST /api/fire_archive/{id}/review` `{status: "accepted"|"rejected"|
  "pending", reason}`: the accept/reject action. Settings permission (an
  administrator; `fire_review` in `/api/station/settings/access`), no
  Actions unlock, no command, audited. Answers the updated record; 400
  when accepting a simulated record or one without a burn. `PATCH
  /api/fire_archive/{id}` needs the same permission.
- `GET /api/apogee_planner`: `available_fires[]` add `fire_ms` and
  `most_recent`; `selected` is true for the most recent fire when
  `settings.fit_fire_ids` is null (the default: only the most recent valid
  fire is used). `excluded_fires[]`: `{id, label, fire_ms, status, why,
  reason, reviewed_by, reviewed_ms, burn_detected, simulated}` for records
  the fit never uses. `motor_fit.fires[]` add `fire_ms`. Show every
  `fire_ms` / `ignition_ms` in local network time; the station sends no
  time text (`apply_preview.basis` no longer holds the plan's time; use
  `apply_preview.computed_ms`).

## 1000 kg input selection

The DAQ's 1000 kg (thrust) input is a station setting, `kg1000_input`, in
the generic settings catalog next to `kg50_input` (label "1000 kg input",
section `loadcells`, permission `calibration_edit`). Values: `amp1` (CH0
through AMP1, the default) and `p5_differential` (connector P5 pins 3/4,
MCP3564R differential CH4-CH5 at gain 4). The app's control comes from
`GET /api/calibration/inputs` ("Load-cell input settings").

- `GET /api/calibration/kg1000_input` returns
  `{selected, board_input, board_age_ms, state}` exactly as
  `/api/calibration/kg50_input` does (`synced`, `syncing`, `mismatch`,
  `no_readback`). The board's input is read from its report stream:
  `DAQ_LOADCELL_CHAMBER` means AMP1, `DAQ_KG1000_SELECTED` with source 1
  means P5.
- `POST /api/calibration/kg1000_input` with `{"input": "amp1" |
  "p5_differential"}` needs `calibration_edit` and is refused with 409
  while a zero capture runs, an event capture is running or an operator recording runs, like the 50 kg input and the DAQ reference; the always-on rolling store alone never refuses it (it has no stop).
  It saves the selection with a new revision stamp
  (`kg1000_input_stamp_ms`) and sends `DAQ_KG1000_INPUT` the way
  `DAQ_KG50_INPUT` is sent (managed variable, seeded at start, re-sent
  while the board reports the other input; Board config shows the
  "1000 kg load-cell input" row).
- Each input keeps its own KG1000 calibration. The active one is `ch1`;
  the other waits in `kg1000_profiles` (keyed `amp1` / `p5_differential`,
  the shape of `kg50_input_profiles`). Switching to an input never
  calibrated leaves `ch1` empty, so KG1000 needs a zero and span on that
  input: an AMP1 calibration never applies to P5. The DAQ's on-board
  coefficients (`DAQ_LOADCELL_CALIBRATION`) are always AMP1's.
- `GET /api/calibration` includes `kg1000_input`, `kg1000_input_stamp_ms`,
  `kg1000_profiles` and `kg1000_profile_status`:
  `selector_supported: true`; `confirmed_input`, the selected input when
  the board's current reports agree with it and null otherwise;
  `needs_calibration`, true when the selected input has no calibration;
  `has_local_archive` (below). The legacy slot is still `ch1`
  (`legacy_channel`, `legacy_input: "amp1"`).
  [Calibration response example](frontend/api.md#calibration-source-information)

## Load-cell input settings

`GET /api/calibration/inputs` (view access, like the per-input `GET`s)
lists every DAQ load-cell input setting so the app renders one control per
setting from the station's description, with no input names of its own:

```json
{"inputs": [
  {"id": "kg1000_input", "label": "1000 kg input",
   "endpoint": "/api/calibration/kg1000_input",
   "choices": [
     {"value": "amp1", "label": "AMP1 · CH0 amplifier / P7", "short_label": "AMP1 / P7"},
     {"value": "p5_differential", "label": "P5 · pin 3 (+) − pin 4 (−)",
      "short_label": "P5 differential",
      "note": "P5 raw readings are differential volts. Calibrate this input on the Calibration page before using kilograms. SD records retain differential ADC samples in volts."}],
   "note": "Selected input uses the fast load-cell scan with a 250 Hz reporting target. Each input keeps its own calibration.",
   "status": {"selected": "p5_differential", "board_input": "p5_differential",
              "board_age_ms": 40, "state": "synced"}}
]}
```

- `id` is the settings catalog id: the app shows the control only when
  `/api/station/settings/access` lists it for the account, and reads the
  saved value under `id` in the `POST endpoint` reply (the calibration file).
- `GET endpoint` returns `status` alone; `POST endpoint` with
  `{"input": value}` selects, needs `calibration_edit`, and is refused with
  409 during a zero capture or a recording (above), and fails closed around
  fill/launch: refused while a fill/launch sequence is active, while the last
  Valve Board report named an active sequence but is no longer current (state
  unknown), and outside the flight states Startup, Idle, Landed and Recovery
  ("... is refused: <reason>"). It is a station setting, not an operator action: it needs no
  Actions unlock, and an unfinished board recovery that closes operator
  commands does not refuse it. Without `calibration_edit` it is 403.
  `POST /api/calibration/chamber_pt` (`{"installed": bool}`) follows the same
  rules (`calibration_edit`, the same fill/launch and flight-state refusals).
  `choices[].value` are
  the only values it takes; `short_label` names the input in status lines;
  `note` (optional) is one line shown while that choice is selected.
- Order: `kg50_input`, then `kg1000_input`.

## Calibration capture limits of the selected input

`GET /api/calibration_config` describes each DAQ load cell (`KG1000`,
`KG50`, the station store) for the input selected now, so the app's
calibration tab keeps no per-sensor constants. Each such sensor carries:

- `raw_label`: the unit the readings are shown in (`V`, or `mV` for the
  differential inputs P5 and P6; the wire always carries volts).
- `input: {id, label, connector, needs_calibration}`: the selected input
  (`amp1`, `p5_differential`, `amp2`, `p6_differential`), its name and
  connector, and true when that input has no calibration yet. Served only,
  never read from `calibration_config.json`.
- `capture_limits: {rail_low, rail_high, max_spread, max_settle,
  outlier_floor, refuse_unsteady}` in volts. A sample at or beyond a rail
  refuses the capture; `rail_low`/`rail_high` are omitted when the readings
  are not volts (the station's own flight model publishes kg). `outlier_floor`
  is the smallest band around the median that is never an outlier (omitted:
  1e-6). `refuse_unsteady: true` refuses a capture that is noisy (median
  absolute deviation over `max_spread`), still moving (first to last third
  over `max_settle`) or jumping (over 10 % outliers); omitted or false only
  warns. Limits a `calibration_config.json` sets for the sensor are kept.

| Input | Rails (V) | max_spread | max_settle | outlier_floor |
|---|---|---|---|---|
| AMP1 (P7) | 0.043431 (amplifier floor) to VREF | 4.3431 mV | 1 mV | 17.37 uV |
| P5 differential x4 (P5 pins 3/4) | +/-0.98 * VREF/4 (no floor) | 10 uV | 5 uV | 1 uV |
| AMP2 (P8) | +/-VREF | 2.4 mV | 2.4 mV | 17.37 uV |
| P6 differential x16 (P6 pins 3/4) | +/-VREF/16 | 20 uV | 10 uV | 1 uV |

VREF is the station's MCP3564R reference setting (`mcp_vref_v`, nominal
2.4 V). P5 reads about 4.56 uV per kg; its 10 uV spread limit is about
2.2 kg, four times the converter's 2-3 uV noise. Example (P5 selected, not
calibrated yet):

```json
{"id": "KG1000", "label": "1000kg", "data_type": "KG1000", "channel": "ch1",
 "raw_label": "mV", "expected_label": "kg", "sender_id": "DAQ",
 "input": {"id": "p5_differential", "label": "P5 differential (x4)",
           "connector": "P5 pins 3/4", "needs_calibration": true},
 "capture_limits": {"rail_low": -0.588, "rail_high": 0.588,
                    "max_spread": 1e-5, "max_settle": 5e-6,
                    "outlier_floor": 1e-6, "refuse_unsteady": true}}
```

For local file compatibility, an optional `kg1000_input_profiles` member
preserves source-keyed JSON during startup migration, restart and ordinary
channel edits. A file predating the archive retains its established
calibration and produces no inferred differential profile. Archive values,
including operator notes and unknown future metadata, stay in the local
calibration file and its backups. They are excluded from calibration HTTP
responses, WebSocket updates, mission documents and recording metadata.
An unrelated editor write cannot replace the station's saved archive.

## Disconnected boards

`GET /api/alerts/disconnections` requires viewing permission. It returns `can_acknowledge` for the caller and one row per currently observed board disconnection. A row contains `source`, the station's display `label`, the condition's `authority` and `occurrence_id`, `raised_at_ms`, `message`, `connected: false` and `acknowledgement`. For example, a successful acknowledgement is `{"acknowledged_by":"example-admin","acknowledged_at_ms":12000}`. The acknowledgement is null until an administrator records it.

After confirmation, an administrator can post `{"authority":"example","occurrence_id":"example-outage","confirm":true}` to the same route. A repeated request returns the original user and time. The station retains a durable audit row for each acknowledged occurrence. Reconnection removes the active row from this view. A later disconnection has its own occurrence. The alert registry, safety conditions and board health are independent of this note. A stale occurrence returns HTTP 409 with `disconnection_changed`. Missing confirmation returns 400 with `confirmation_required`. A signed-in viewer without administrator rights receives 403 with `admin_required`. Each of these replies includes a displayable `reason`.

A newly saved disconnection acknowledgment sends the WebSocket hint `DisconnectionNotesChanged`. Authorized viewers reread `GET /api/alerts/disconnections` for the current board and receipt. Repeating an already recorded acknowledgment preserves its actor and time.

The condition snapshot also supplies `outage_ack_targets`. Each entry identifies the active displayed occurrence and the exact board disconnection an administrator can acknowledge. For example, the target `{"condition_authority":"station-a","condition_occurrence_id":"station-a:4","outage_authority":"station-a","outage_occurrence_id":"station-a:3","source":"VB"}` links two distinct records. A standalone outage links to itself. Match both authority and occurrence, then check the caller's grant and note on the existing disconnections route. Send the outage authority and ID on explicit confirmation. A condition occurrence ID belonging only to the displayed error is refused.

A link requires the station's explicit missing-fresh-reading reason and a current, separately observed outage for the same board. When there is no `board_offline:VB` row (Startup raises none, and a Valve Board never heard since the station started has no outage edge) but the station does not hear the Valve Board, the tank pressure error itself is the outage: its target links to itself, its `cause_id` is `board_offline:VB`, and the disconnections route lists it (source `VB`, the error's message) for an administrator to acknowledge. This covers an error restored from before a restart (`state: "unknown"`, no reading this session): it stays Unknown until a reading proves trust (then it resolves) and is never cleared by the acknowledgement. When the Valve Board is heard again the link ends. During that overlap, the active error's snapshot `cause_id` identifies the board outage; both original condition keys and raw severities remain in `records`. The prioritized list contains the error. On a different reason, reconnection or unknown evidence the link ends, and each remaining active condition has its own cause. An acknowledgment records who reviewed the outage. The active error and its attention count stay visible. A subsequent outage has its own review identity.

Acknowledging only writes the audit row: no command, no change to a condition, a refusal or board health. A safety condition is never hidden by it, also during fill or armed: the acknowledged error stays in `records` (and, while active, in `active_display_occurrence_ids`), shown as acknowledged. Pairs covered: the tank pressure stale-reading error with the Valve Board outage. Not paired (no typed cause links them, so each stays its own row): PT sensor faults and the other PTs, load-cell (DAQ) readings and the DAQ outage, and clock alerts; they come through the legacy alert path, not typed condition keys.
