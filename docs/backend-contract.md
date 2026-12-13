# Backend contract

## 1000 kg input selection

The DAQ's 1000 kg (thrust) input is a station setting, `kg1000_input`, in
the generic settings catalog next to `kg50_input` (label "1000 kg input",
section `loadcells`, permission `calibration_edit`). Values: `amp1` (CH0
through AMP1, the default) and `p5_differential` (connector P5 pins 3/4,
MCP3564R differential CH4-CH5 at gain 4).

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

For local file compatibility, an optional `kg1000_input_profiles` member
preserves source-keyed JSON during startup migration, restart and ordinary
channel edits. A file predating the archive retains its established
calibration and produces no inferred differential profile. Archive values,
including operator notes and unknown future metadata, stay in the local
calibration file and its backups. They are excluded from calibration HTTP
responses, WebSocket updates, mission documents and recording metadata.
An unrelated editor write cannot replace the station's saved archive.
