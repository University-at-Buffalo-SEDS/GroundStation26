# Backend contract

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
  409 during a zero capture or a recording (above). `choices[].value` are
  the only values it takes; `short_label` names the input in status lines;
  `note` (optional) is one line shown while that choice is selected.
- Order: `kg50_input`, then `kg1000_input`.

For local file compatibility, an optional `kg1000_input_profiles` member
preserves source-keyed JSON during startup migration, restart and ordinary
channel edits. A file predating the archive retains its established
calibration and produces no inferred differential profile. Archive values,
including operator notes and unknown future metadata, stay in the local
calibration file and its backups. They are excluded from calibration HTTP
responses, WebSocket updates, mission documents and recording metadata.
An unrelated editor write cannot replace the station's saved archive.
