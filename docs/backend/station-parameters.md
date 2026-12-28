# Station parameters

Values that describe the station's equipment and are set ahead of time: the N2 and N2O regulator set pressures,
the N2 bottle pressure, the Flight Computer's heading reference and the load-cell recalibration threshold. The station serves them as one generic list, and the dashboard renders whatever the list
contains in **Settings > Ground Station** (`backend/src/station_parameters.rs`). Adding a parameter is a station
change only: a new entry in `DEFINITIONS` appears in the UI without a UI release.

These are display and simulation inputs. **No fill, vent, dump, abort or Launch decision reads them**, so a change
can never delay or refuse a command (Manual Abort included). Pressure limits that do act (the GSE pressure ceiling,
overpressure relief and abort) stay in the GSE settings (`/api/gse/config`, Settings > Ground Station > Sequences &
limits).

## Setting them before an operation

1. Sign in with an account that may send commands (the same rule as the fill targets and the GSE settings).
2. Open **Settings > Ground Station > Fill & launch**. The **Fill system supply** card lists the parameters, each with
   its unit, range and default; the (i) button explains what uses it.
3. Read the regulators' dials and the N2 bottle gauge, type the values and press **Save**. Values outside the range
   are refused before anything is saved; **Use default** returns a parameter to its default.
   The recalibration threshold is in **Settings > Ground Station > Loadcells** (card Calibration) and needs
   calibration edit access instead.
4. The station keeps the values across restarts. Each change is a station message ("Station parameters changed by
   ...") and an audit entry.

Accounts without command permission do not see the parameters at all (no read-only card); see
[settings-access.md](settings-access.md). The values are per station: an RRLS keeps its own.

## Set point above a regulator (warning)

A pressure set point the station is asked to reach that is above the regulator feeding it cannot be reached: the
regulator stops the supply first. N2 and N2O have **separate regulators**. The station warns about each one:

| Set point (where it is set) | Regulator |
| --- | --- |
| N2 fill target pressure (Fill & launch, fill targets) | N2 regulator set pressure |
| GSE nitrogen test target, the last step (Sequences & limits; above the empty-tank baseline) | N2 regulator set pressure |
| Cold Flow nitrogen target, when set (Sequences & limits) | N2 regulator set pressure |
| N2O fill target pressure, the nitrous **tank** target (`nitrous.target_pressure_psi`, Fill & launch) | the supercharge rule below |

**Supercharge rule** for the nitrous tank target (`supply_warnings::tank_rule`; the apogee planner uses the same rule
and words, [apogee-planner.md](../apogee-planner.md)):

- **Supercharged**: GSE Supercharge is configured (Sequences & limits, a maximum added nitrogen mass is set). Nitrogen
  raises the tank to its target, so the **N2 regulator** caps it.
- **Not supercharged**: Supercharge is off (no maximum added nitrogen mass, the GSE default). The tank reaches at most
  the **N2O regulator** set pressure (and the N2O vapour pressure, which the station does not know here), so the N2O
  regulator caps it.
- **Not known**: on an RRLS (it does not mirror the primary's GSE settings), or before the GSE settings were first
  read. The station checks against the N2 regulator and says the state is not known.

No N2O-side set point other than the tank target exists today; one would be checked against the N2O regulator.

The warning gives both values and the reason, e.g. "N2 fill target 1100 psi is above the N2 regulator set pressure
1000 psi; it can't be reached." The tank target's warning adds which rule applied, e.g. "N2O fill target 750 psi is
above the N2O regulator set pressure 650 psi; it can't be reached (Supercharge is off, so the tank is not supercharged
and reaches at most the N2O regulator set pressure and the N2O vapour pressure)." or "... above the N2 regulator set
pressure 800 psi; it can't be reached (the tank is supercharged with nitrogen, so the N2 regulator caps it)." Equal is
not above. It is:

- in `warnings` of `GET /api/station/parameters` (and the `PUT` reply), so Settings shows it beside the values;
- posted on the station's warning channel (the dashboard's warnings and a temporary notification) when it appears or
  its values change, with a note when it clears. The station checks once a second, so either value changing (here,
  in the fill targets, in the GSE settings or from a paired station) updates it.

It is a warning only: nothing is refused, changed or delayed because of it. No fill, vent, dump, abort or Launch
decision reads it, and the once-a-second check only tries the GSE lock (when a command holds it, the last GSE set
points are used), so it never waits on or delays a fill, a sequence or Manual Abort. An RRLS checks only its fill
targets (it does not mirror the primary's GSE settings), with the supercharge state not known.

| Id | Label | Unit | Range | Default | Used by |
| --- | --- | --- | --- | --- | --- |
| `n2_regulator_set_psi` | N2 regulator set pressure | psi | 0-3000 | 1000 | Live diagrams (regulator `n2_reg`, never above the N2 bottle); the station's software simulator (testing mode) pressurises the tank up to it |
| `n2o_regulator_set_psi` | N2O regulator set pressure | psi | 0-1500 | 750 | Live diagrams (regulator `n2o_reg`, never above the drawn 745 psi bottle vapour pressure); the software simulator lets liquid in only below it and below the bottle's vapour pressure |
| `n2_bottle_psi` | N2 bottle pressure | psi | 0-6000 | 2200 | Live diagrams (bottle `n2_bottle` label; caps the drawn N2 regulator pressure) |
| `recalibrate_offset_kg` | Suggest recalibration above (section `loadcells`, card Calibration; edit: calibration edit access) | kg | 0.1-100 | 2 | The Calibration page suggests recalibrating a load cell whose drift (how far its current zero is from the zeros its points were captured against, on its fit) is larger. It is served as `sensors[].recalibrate_offset` on the kg sensors of `/api/calibration_config` ([calibration-rezero.md](calibration-rezero.md)). A suggestion only: no reading or decision uses it |
| `kg1000_rated_kg` | DAQ 1000 kg cell rated load (section `loadcells`, card Thrust cell readings; edit: calibration edit access) | kg | 100-5000 | 1000 | The burn report and the motor review ([apogee-planner.md](../apogee-planner.md) section 8): readings of the DAQ's 1000 kg cell (SD file and telemetry) up to this load are thrust; above it a reading is left out, and when readings stay above it (4 in a row, not pinned at one value) the report names them (flag `kg1000_above_rating`; inside the burn the impulse and peak are lower bounds). Analysis only: no reading, fill, vent, dump, abort or Launch decision uses it |
| `htfp_kg1000_rated_kg` | HTFP 1000 kg cell rated load (card Thrust cell readings) | kg | 100-5000 | 1000 | The same for the HTFP's 1000 kg cell (its SD file and live stream) |
| `kg1000_spike_ratio` | 1000 kg cell spike share (card Thrust cell readings) | (share of the load) | 0.1-5 | 0.5 | The burn report's spike test on both 1000 kg cells: a reading further than this share of the load (at least of the floor below) from the median of its 7 readings is a spike and is left out (flag `kg1000_spikes`); a change that holds for 4 readings is kept. The default comes from the recorded fires (apogee-planner.md section 8, `scripts/burn_outlier_evidence.py`); raise it for a stand that rings harder. Analysis only |
| `kg1000_spike_floor_kg` | 1000 kg cell spike floor (card Thrust cell readings) | kg | 1-500 | 50 | The load the spike share is taken of at least, so near zero load a reading is a spike only beyond share × floor (25 kg by default) |
| `fill_dump_empty_mass_kg` | Empty: mass at or below (card Fill and dump test) | kg | 0-1 | 0.10 | The fill and dump test's empty rule ([fill-dump-test.md](fill-dump-test.md)); ends its recording only, never moves a valve |
| `fill_dump_empty_pressure_psi` | Empty: tank pressure at or below | psi | 0-50 | 5 | As above |
| `fill_dump_empty_hold_s` | Empty: held for (integer) | s | 5-120 | 10 | As above |
| `fill_dump_fault_mass_kg` | Sensor fault: mass below | kg | -5-0 | -0.5 | A fill mass below this is a load-cell fault, never empty; the test holds its state and shows the fault |
| `fc_heading_reference_deg` | FC heading reference (section `flight`, card Vehicle attitude) | ° | 0-360 | 0 | The vehicle attitude's compass heading: the bearing the FC's +X faces when it calibrates on the pad (the FC has no magnetometer); the maps and watches point the rocket by it ([vehicle-attitude.md](../vehicle-attitude.md)) |
| `stream_voice_levelling` | Level crew voices in the stream (section `network`, card Stream audio; `"control":"boolean"`, choices On = 1 / Off = 0) | | 0-1 (integer) | 1 | Stream voice levelling ([crew-voice.md](crew-voice.md#stream-voice-levelling)): each voice in the stream's audio brought to the same loudness; the voice chat itself is unchanged |
| `stream_voice_level_dbfs` | Stream voice level (card Stream audio) | dBFS | -30 to -12 | -20 | The target loudness (short-term RMS) of each voice in the stream while levelling is on |

The defaults reproduce what the diagrams drew before the parameters existed (N2 regulator 1000 psi, N2 bottle
≈2200 psi). The N2O default of 750 psi is just above the bottle's 745 psi vapour pressure, so until a lower value is set
the drawing and the simulator behave as they did without the N2O regulator (both use the lower of the two, 745 psi). The firmware simulator's plant has its own
N2 regulator setpoint (FirmwareSimulator `native_physics.rs` `n2_regulator_psi`, 1000 psi) and no N2O regulator; the
station does not pass these parameters to it.

The live diagrams pick up a change the next time the dashboard loads them (reopen the page or the diagram).

## API

All replies are JSON with `Cache-Control: no-store`. Refusals are `{"error": "..."}`.

### `GET /api/station/parameters` (ViewData)

```json
{
  "version": 1,
  "revision": 3,
  "parameters": [
    {
      "id": "n2o_regulator_set_psi",
      "label": "N2O regulator set pressure",
      "section": "mission",
      "group": "Fill system supply",
      "unit": "psi",
      "type": "number",
      "min": 0.0, "max": 1500.0, "step": 5.0,
      "default": 750.0,
      "value": 650.0,
      "configured": true,
      "help": "The outlet pressure ...",
      "edit_permission": "send_commands",
      "editable": true,
      "updated_at_ms": 1767225600000,
      "updated_by": "operator"
    }
  ],
  "warnings": [
    {
      "id": "n2o_fill_target",
      "target": "N2O fill target",
      "target_psi": 750.0,
      "regulator": "n2o_regulator_set_psi",
      "regulator_label": "N2O regulator set pressure",
      "regulator_psi": 650.0,
      "sections": ["mission", "sequences"],
      "basis": "no_supercharge",
      "message": "N2O fill target 750 psi is above the N2O regulator set pressure 650 psi; it can't be reached (Supercharge is off, so the tank is not supercharged and reaches at most the N2O regulator set pressure and the N2O vapour pressure)."
    }
  ]
}
```

- `section` names a Settings > Ground Station section by its key (`mission` = Fill & launch, `loadcells`,
  `sequences`, `flight`, `network`, `safety`); a client that does not know a key shows the parameter under Fill &
  launch. `group` is the card it shares with the other parameters of that group; the list order is the display order.
- `type` is `number` or `integer`. `step` is the input increment; the station checks only the range (and whole numbers
  for `integer`).
- `value` is the effective value: the saved one when `configured`, otherwise `default`.
- `edit_permission` is who may change it, in the station's permission terms: `send_commands` (the supply and
  heading parameters), `calibration_edit` (calibration edit access: `recalibrate_offset_kg`) or `admin` (reserved for administrator-only parameters, the launch site's rule). `editable` says whether the
  requesting account may.
- Each parameter's definition also declares whether the UI confirms a change first and what the dialog says it
  affects; they are served with the parameter's `parameter:<id>` row of the settings access list
  ([settings-access.md](settings-access.md)), not in this list.
- `control` and `choices` are present only for a parameter with named values: `"control":"boolean"` is an on/off
  switch (an `integer` 0-1 with exactly two `choices`, `{value, label}`), shown as a switch rather than a number
  field (the settings select rule: more than three options would be a select). Today only `stream_voice_levelling`.
- `updated_at_ms`/`updated_by` are null for a parameter at its default.
- `warnings` lists each set point above its regulator ([above](#set-point-above-a-regulator-warning)), empty when
  none: `{id, target, target_psi, regulator, regulator_label, regulator_psi, sections, basis, message}`. `regulator`
  is the parameter id; `sections` are the Settings > Ground Station section keys where the values are edited (the tank
  target adds `sequences`, where Supercharge is configured); `basis` is, for the tank target (`n2o_fill_target`)
  only, the supercharge rule that chose the regulator (`supercharge`, `no_supercharge` or `supercharge_unknown`), and
  `null` for the nitrogen set points; `message` is the text to show.

### `PUT /api/station/parameters` (ViewData, plus each parameter's `edit_permission`)

```json
{"expected_revision": 3, "values": {"n2o_regulator_set_psi": 650, "n2_regulator_set_psi": null}}
```

`null` returns a parameter to its default. The request is all or nothing: every id and value is checked first.

| Status | When |
| --- | --- |
| 200 | Saved (or nothing changed): the list as `GET` returns it. `revision` increases by one when anything changed. |
| 400 | Not JSON of this shape, an unknown field or id, a value that is not a number, or no values. |
| 403 | The account lacks a parameter's `edit_permission` (`"Changing ... requires command permission."`). |
| 409 | `expected_revision` is not the current revision. The body adds `current`, the list now. |
| 413 | Body over 16 KiB. |
| 422 | A value outside its range or not a whole number for `integer` (`"... must be between 0 and 1500 psi."`). |
| 500 | The file could not be written; nothing changed. |

### `GET /api/station/parameters/audit` (ViewData)

`{"entries": [{"at_ms", "by", "id", "label", "from", "to", "reset"}]}`, oldest first, the last 200 changes. `from` and
`to` are effective values (a reset's `to` is the default).

## Storage

`station_parameters.json` beside the station database (the GS data directory), written atomically (temporary file,
fsync, rename): `{"version": 1, "revision", "values": {id: {"value", "updated_at_ms", "updated_by"}}, "audit": [...]}`.
At start an unreadable file, an unknown id or an out-of-range value is logged and ignored (the default applies).

A replay bundle snapshots the list as `config/station/station_parameters.json`, so an offline replay shows the values
at export, read-only.

Contract fixtures: `backend/tests/contract-fixtures/station-parameters/` (list as operator and viewer, saved change,
out of range, refused, stale revision, audit).
