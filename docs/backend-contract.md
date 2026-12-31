# Backend contract

## Motor provider and grain

Full description: [motor-provider.md](motor-provider.md).

- `GET /api/station/simulator` (public, read-only, `no-store`):
  `{provider, inactive_reason, label, program_version, api_version,
  capabilities, model: {provider, label, program_version, program_commit,
  program_release, api_version, reason}, motor_provider: {provider, label, reason,
  program_version, program_commit, program_release, api_version}}`.
  `program_release` is the FlightForge release tag installed (e.g. `v1.4.0`),
  null for a commit or branch installed for testing and for the built-in model. `provider` is the app's one sidebar entry: `flightforge`
  only when the station serves FlightForge's own pages (`capabilities`
  lists `worker_rpc`, the worker protocol the FlightForge page uses), else
  `station` (the built-in Simulator); the app never shows both.
  `inactive_reason` says why the other entry is not shown, or is null when
  there is nothing to say (the built-in Simulator). This station
  does not serve `worker_rpc` yet, so it answers `station` even with
  FlightForge installed; its `label` (the one entry's name) is then
  "FlightForge" and `title` (the page's) "Simulator · FlightForge", as the
  Simulator page's runs fly FlightForge's burn (`model`; `capabilities`
  adds `simulator_runs`); otherwise both are "Simulator". `model.reason` is
  null, except with an installed FlightForge that cannot be used: then it
  says why once, for the Simulator page only. With FlightForge not
  installed nothing mentions it.
  `motor_provider.provider` (`flightforge` or
  `built-in`) is who predicts the burns, with the `reason`. With FlightForge
  not installed, `motor_provider.reason` is null: nothing asked for it, so
  the app shows no warning, alert or status about FlightForge. Installed but
  unusable, `reason` is its one status ("FlightForge is installed but not
  usable: ..."), shown on the motor prediction card, never as an alert.
  Older stations omit the route (404 or the web shell): treat as `station`.
  Reasons never hold absolute paths.
- `GET /api/station/motor-prediction` (ViewData) and `PUT` (SendCommands,
  `{expected_revision, values: {id: string|null}}`): the provider (`{id,
  label, inactive_reason, program_version, program_commit, program_release,
  api_version, unavailable}`; commit and release are the installed
  FlightForge's, null when unknown) and a generic list of `select` settings (`motor_grain`, and `flightforge_motor`
  with FlightForge), each `{id, label, section, group, type, options: [{value,
  label, is_default, disabled, reason}], value, default, configured, help,
  edit_permission, editable, edit_reason, updated_at_ms, updated_by}`, plus
  `setup` `{provider, provider_label, motor: {name, sha256, sha256_short},
  grain, grain_label, grain_source, purpose, motor_source, motor_reason,
  refusal}`: what a prediction uses now. The built-in model's `motor` adds
  `derived_from: {name, sha256, sha256_short}` when its file names the motor
  file its motor values were written from (docs/motor-data.md); show it as
  "from NAME (sha256_short)". It is absent otherwise. `default` is what applies
  while `value` is null: the station's default motor for the station mode's
  purpose (`static_fire` in test fire and integrated ground test modes,
  `flight` otherwise), or the motor file's grain default; show it as the
  select's default, never as a set value. `setup.motor_reason` says why this
  motor ("set by NAME", "default for static fire", "the only motor"); show it
  beside the motor. A grain option's `value` is the grain id (stored and sent
  in `PUT`), `label` the plain name from the motor file ("Star (default)"; the
  id when the file gives none) and `is_default` marks the option that applies
  while the setting is unset (the grain default, or the default motor). Show
  `label`. `editable` false comes with `edit_reason`; the station reads the
  session from `Authorization: Bearer` only, so the card's requests must send
  it (without it the reply is the anonymous, view-only card).
  `provider.motor_defaults` is `{static_fire, flight, problem}` with
  FlightForge, else null. The pre-fire checklist shows `setup.grain_label`
  (else `setup.grain`) read-only; it is set only on this card. Both ids are in
  `/api/station/settings/access`.
- Burn reports: `predicted` adds `provider`, `provider_label`, `motor_file:
  {name, sha256, sha256_short}` (`sha256_short`: its first 12 characters, for
  display) and `grain_source` (`record`, `setting`,
  `motor_file_default`); the report adds `predicted_unavailable` (why there is
  no prediction) and `motor_setup` (the capture's stamp); a prediction made
  with another provider, motor file version or grain than the stamp has the
  warning flag `motor_setup_mismatch`. Every report, a custom-window review's
  included, takes the stamp and the purpose (the motor the prediction
  resolves) from the recording: its recorded station mode, else the stamp's
  `purpose`; without a stamp `motor_setup` is the station's setup for that
  purpose, and with neither a mode nor a stamp the station's mode now
  (docs/motor-provider.md, "Stamps and the mismatch flag").
- Replay bundles: `derived/review_inputs.json` adds `motor_setup` (what a
  review of the recording stamps: the capture's stamp, else the station's
  setup at export for the recording's purpose) and `prediction_refusal` (why
  the station's provider could not predict for that purpose at export; null
  when it could). The app's offline custom-window review uses both
  (docs/backend/replay-bundle.md).
- Live prediction: the motor prediction block adds `provider_burn`
  `{key, predicted, reason, computed_ms, computing}` and `motor_setup`.
- Captures: `details.motor_setup` holds the setup at the capture's start.
- Captures: `details.daq_launch_file` is the automatic DAQ launch-file
  fetch's verdict, `{state, message, checked_at_ms, listed}`; `state` is
  `attached`, `still_open`, `not_attached` or `none_matching`, `message` is
  plain text to show as is, `listed` the `/LAUNCH` names the DAQ listed
  ([daq-sd-and-flight-ota.md](daq-sd-and-flight-ota.md)).
- `GET /api/sd_download` adds `launch_fetch`: `{state, message,
  updated_at_ms}` of the automatic fetch (`waiting`, `listing`, `fetching`,
  `done`, `failed`), or null before the first one.

## Fire archive and the planner's fires

Full description: [apogee-planner.md](apogee-planner.md) sections 2 and 9.

- `GET /api/fire_archive` (ViewData): `{fires: [...]}`, accepted records
  first (newest at the top), then pending, then rejected, each group newest
  first. A record that is surely no fire is left out: its measured total
  impulse is under 100 N·s (or peak under 50 N, `burn_detected: false`),
  nothing else shows a burn (no valid chamber peak of 30 psig or more, no
  burn time or burn phases of 0.5 s or more from the traces, no fill loss
  of 1 kg or more through the burn) and no administrator accepted it.
  `?include_no_burn=1` lists it too (audit, delete). Anything ambiguous
  stays listed: dead, flat or clamped load cells read about 0 N·s at a
  real fire (its `reason` then says to check the load cells), and a record
  whose impulse was never measured (a seed or import) is listed. Each record: `id`, `label`
  (plain: "Test fire" or "Simulated burn", or an operator's own; never a
  date or a mode name), `ignition_ms` (epoch ms in network time, the clock
  of `GET /api/network_time`; null when unknown: show `date`), `date` (UTC
  day, for older clients), `source`, `burn_detected`, `simulated`, `in_fit`,
  `status_label` ("Accepted", "Rejected" or "Pending review": the short
  status to show), `reason` (the station's plain-language sentence for the
  status, sentence case, e.g. "The large load cell did not take the load,
  so only a lower bound of the impulse is known."; show it as given),
  `review: {status: pending|accepted|rejected, reason, reviewed_by,
  reviewed_ms, exclude_from_fit, notes}` (`review.reason` is the stored
  text), the measured values and `quality_flags`. Optional
  `unreliable_readings: [{channel ("kg1000" | "kg50"), from_s, to_s,
  reason}]`: load-cell readings of this fire known to be wrong (s from the
  burn report's ignition reference); the burn report of any recording of
  the fire leaves them out (apogee-planner.md section 8.2). Absent when
  none. A record without a burn
  is rejected by the station (`reviewed_by: "station"`). Fires recorded in
  HITL mode on real hardware are test fires (`simulated: false`); only
  simulated firmware or the flight sim make a record simulated.
  `capture_id` names the recording the fire came from only while that
  recording is on the station (it downloads from `/api/recordings/{id}/...`);
  `capture_missing` is `false` then, and `true` with `capture_id: null` when
  that recording was deleted: the fire stays listed with its own curves
  (`/api/fire_archive/{id}/thrust`) and figures, and no client offers a
  download that cannot work. A fire that never had a recording has neither.
- `POST /api/fire_archive/{id}/review` `{status: "accepted"|"rejected"|
  "pending", reason}`: the accept/reject action. Settings permission (an
  administrator; `fire_review` in `/api/station/settings/access`), no
  Actions unlock, no command, audited. Answers the updated record; 400
  when accepting a simulated record or one without a burn. `PATCH
  /api/fire_archive/{id}` needs the same permission.
- Readings marked unreliable (apogee-planner.md section 8.2): a burn
  report (`GET /api/burn_reports/{id}`) whose fire's archive record has
  `unreliable_readings` carries the marks it applied as
  `unreliable_readings` (each also with `fire_id`, the record) and the flag
  `readings_marked_unreliable` (`warn`; channel, span, readings left out,
  reason), shown as any flag. Absent on every other report.
- Merged data and gaps (full description: apogee-planner.md section 9.1).
  Burn reports (`GET /api/burn_reports/{id}`) and fire records add
  `channels[]`, one per channel with data: `{channel ("kg1000" | "kg50" |
  "tank" | "chamber"), label, unit, primary_source, sources: [{source, kind
  ("sd" | "radio"), rows, rate_hz}], rows, effective_rate_hz,
  sample_rate_hz, window_from_s, window_to_s, gap_threshold_ms, gaps:
  [{from_ms, to_ms, from_s, to_s, duration_s, overlaps_burn}],
  longest_gap_s, gap_total_s, gap_overlaps_burn, filled: [{from_s, to_s,
  source, rows}], filled_spans, degraded: [{from_s, to_s, received_pct,
  longest_gap_s, overlaps_burn}], summary: [string]}`. `degraded` are
  stretches of 1 s or more where samples came only in bursts (under half
  the slowest source's rate); `summary` has one line per degraded stretch
  and per gap of 0.5 s or more not overlapping one. `*_s` are seconds
  from the ignition reference, `*_ms` network-time epoch ms. Show each
  `summary` line as given (e.g. "Tank PT mostly not received T-9.50 s …
  T+2.00 s (11.50 s): 17 % of samples, longest gap 0.96 s, during the
  burn") and never draw a trace across a gap. A gap or
  degraded stretch overlapping the burn adds the quality flag `data_gap_in_burn` (`warn`);
  fire records add top-level `gap_overlaps_burn`. Records and reports made
  before this have `channels: []`.
- `GET /api/fire_archive/{id}/thrust` adds `channels` (as above).
- `GET /api/fire_archive/{id}/samples` (ViewData, `text/csv`): the merged
  samples at full rate, `t_ms,t_s,channel,value,source` (`source` as in
  `sources[]`; `inf`/`-inf` over range); `?every_ms=N` thins to the first
  sample per channel per N ms, keeping both edges of every hole. 404 when
  the record has none (seeds, imports, records from before this).
- `GET /api/apogee_planner`: `available_fires[]` add `fire_ms` and
  `most_recent`; `selected` is true for the most recent fire when
  `settings.fit_fire_ids` is null (the default: only the most recent valid
  fire is used). `excluded_fires[]`: `{id, label, fire_ms, status,
  status_label, why, reason (the record's plain sentence), reviewed_by,
  reviewed_ms, burn_detected, simulated}` for records
  the fit never uses. `motor_fit.fires[]` add `fire_ms`. Show every
  `fire_ms` / `ignition_ms` in local network time; the station sends no
  time text (`apply_preview.basis` no longer holds the plan's time; use
  `apply_preview.computed_ms`).

## List previews of saved fires and flights

Each row of `GET /api/fire_archive` and `GET /api/recordings/flights` carries
`preview`, a small chart to draw on the row's card (the app, FlightForge's
station integration) without downloading the record. Code:
`backend/src/recording_preview.rs`.

- Shape: `preview: {x_s: [...], y: [...], kind}`, the two arrays the same
  length, at most 100 points, in time order. `kind` is `"thrust_n"` (a fire:
  thrust in N against seconds from ignition, from the record's thrust curve,
  the burn report's) or `"altitude_m"` (a flight: altitude in m against
  seconds from the flight review's curve zero, T-0, liftoff or Launch
  acceptance, from the flight's best data, `replay_id`). `x_s` to 0.01 s, `y`
  to 0.1. `preview` is null when the record has no such data.
- The downsampling keeps each bucket's minimum and maximum, so the peak
  thrust and the apogee survive.
- Computed once (when the fire's curve or the flight's capture is saved, else
  on the record's first list) and kept beside the record in `preview.json`
  (the fire's archive folder, the capture's folder). The file names the data
  it was made from, so a list reads only it; a record whose data changed (a
  board SD file merged in, a curve rewritten) gets a fresh preview on its next
  list. The first list after an upgrade reads each older flight's capture
  once. Read only otherwise.
- Fixtures: `fire-archive/list` and `replay-flights/list`.

## Load-cell FFT analysis

Recorded data only ([loadcell-oscillation.md](loadcell-oscillation.md);
the DSP in [fft-analysis.md](fft-analysis.md)). Each stand load cell's
spectrum over a window of a recording, its peaks and likely stand
resonances, a spectrogram, the quiet, burn and tail spectra, and a
zero-phase filter of the derived thrust. The recommended filter is on by
default. Code: `backend/src/flight_review/oscillation.rs`, DSP
`backend/src/spectral/`.

The analysis:

- `GET /api/flight_review/recording/{id}/oscillation` (ViewData) and
  `POST .../oscillation/preview` (ViewData, body: settings; nothing saved)
  answer:
  `{format: "seds-gs-loadcell-oscillation", version: 2, source_id, label,
  simulated, ignition_ms, ignition_source, burn_end_s, settings,
  settings_origin: "saved"|"default"|"request", saved: {saved_by,
  saved_ms}|null, can_save, windows: [{id, label, from_s, to_s}], window,
  reference_window, channels: [...], mode: "off"|"auto"|"manual",
  mode_label, applied, recommended: {notches, lowpass_hz,
  envelope_bandwidth_hz, notch_from_hz, ripple_kg, reasons}, filter_label,
  impulse_change_pct, derived: [...], thrust_raw, thrust_filtered,
  suggested_notches, fft: {signals, windows, max_points, defaults}, runs:
  [{id, spec, saved_by, saved_ms}], notes}`.
- Each channel has:
  - `key`, `label`, `unit` (show as given), `sources`, `samples`,
    `sample_rate_hz`, `nyquist_hz`, `resampled`, `gaps`, `max_gap_s`,
    `over_range_samples`;
  - `window_name`, `detrend`, `fft_size`, `resolution_hz`, `enbw_bins`,
    `effective_resolution_hz`, `window_width_hz`, `step_hz`;
  - `spectrum` and `spectrum_filtered` (`[Hz, amplitude]` at even
    `step_hz`, peak-held, 0 Hz to Nyquist);
  - `window_spectra: [{id, label, from_s, to_s, resolution_hz, step_hz,
    spectrum}]`;
  - `spectrogram: {times_s, freqs_hz, db, db_min, db_max, window,
    segment_s, overlap, resolution_hz, enbw_bins}|null`;
  - `peaks: [{freq_hz, amplitude, floor, prominence_db, width_hz,
    excess_width_hz, q, q_lower_bound, narrow, in_reference_window,
    likely_stand_resonance, notched, suggested_notch, reasons}]`;
  - `raw`, `filtered`, `filters_applied`, `notes`, `error`.
- Each derived row is `{key, label, unit, raw, filtered, change, change_pct,
  flag}`.
- 422 `{error}` without a burn.
- Settings: `{window: "pre"|"burn"|"tail"|"custom", custom_from_s,
  custom_to_s, mode: "off"|"auto"|"manual", notches: [{freq_hz, q}],
  lowpass_hz, thresholds: {...}}`. Every field is optional; the default mode
  is `auto`, and `manual` needs a notch or a low-pass. 400 with the reason.
- `PUT .../oscillation/settings` (body: settings): an administrator,
  `loadcell_oscillation` in `/api/station/settings/access`; 403 otherwise.
  Answers the analysis (`settings_origin: "saved"`).
- `GET .../oscillation/export.csv` and `.../export.zip` (ViewData): the
  analysis with the saved settings, as CSV, or as the export ZIP (README,
  report.json, full-resolution fft.csv, readings per sensor as read and
  resampled, thrust.csv, burn-curve.csv, spectrograms, saved runs).

Custom FFT runs:

- `POST .../oscillation/fft` (ViewData), body `RunSpec` → `RunResult`
  (loadcell-oscillation.md section 6). `GET
  .../oscillation/fft.csv?spec=<RunSpec JSON>` (ViewData) is its CSV, with
  every bin.
- `POST /api/flight_review/fft_plan` (ViewData), body `{spec,
  sample_rate_hz, samples}` → `Plan`, or 422 `{error}` for impossible
  settings. It reads no recording.
- `PUT .../oscillation/runs` (body `RunSpec`) and `DELETE
  .../oscillation/runs/{run}`: an administrator (`loadcell_oscillation`);
  answer `{runs}`.

## Deleting saved data

Event captures and legacy recordings (with everything stored beside them),
saved simulator runs and fire archive records can be deleted from the app.
The station stores no FlightForge runs (FlightForge is a separate program
that keeps its own files): `flightforge_run` items are refused with that
reason. Code: `backend/src/data_delete.rs`.

- **Permission.** An administrator: `delete_saved_data` (section `flight`,
  `requires: [["admin"]]`) in `/api/station/settings/access`. Not the
  Actions unlock; nothing is sent to a board. Others get 403.
- `POST /api/data/delete/preview` and `POST /api/data/delete`, body
  `{items: [{kind, id}], protected: false, accepted_fire: false, device}`
  (1 to 200 items; a repeated item is handled once). `kind`: `recording`
  (a `/api/recordings` id: `event.<type>.<folder>.db`, an attachment
  `event.<type>.<folder>.<file>.db`, or `groundstation_recording_<stamp>.db`),
  `sim_run` (`sim-<ms>-<hex>`) or `fire_archive` (a record id). `device`:
  the device's name for the audit (else its User-Agent).
- **Preview** (removes nothing): `{items: [plan], would_delete, total_bytes,
  needs}`. Each plan: `{kind, id, label, status, found, protected,
  protected_reason, accepted_fire, consequence, needs, refusal, bytes,
  files: [{path, bytes, what}], linked: [{kind, id, label, action, note}]}`.
  `status`: `would_delete`, `needs_confirmation` (`needs` names the missing
  flags: `protected`, `accepted_fire`), `refused` (`refusal` says why; no
  flag overrides it) or `not_found`. `files` is every file that would be
  removed, relative to the data folder (`what`: `recording`, `manifest`,
  `burn_report`, `csv`, `board_sd`, `attachment`, `fire_record`, `trace`,
  `sim_run`, `file`); `linked` lists what goes with it (`action:
  "deleted"`: its burn report, board SD launch files, CSV exports,
  attachments) and what stays (`"kept"`: the fire archive record made from
  a capture, the capture of a fire record). Show `protected_reason`,
  `consequence` and the files in the confirmation dialog, then send the
  same items with the flags the user confirmed.
- **Delete:** `{deleted, bytes_freed, not_deleted, results: [plan]}` with
  per-item `status` `deleted`, `needs_confirmation`, `refused`,
  `not_found` or `failed` (`refusal` holds the error). The station plans
  each item again and removes only what that plan names.
- **Protected** (needs `protected: true`): a fire capture (it holds a burn
  report, or the fire archive has a record of it), a launch capture, an
  operator's saved capture (Manual kind: "Save last 5 minutes" and
  snapshots), a pinned simulator run, every fire archive record that is not
  simulated (whatever `burn_detected` says). An attachment inherits its
  capture's protection.
- **The motor fit's fire** (needs `accepted_fire: true`): a fire archive
  record the motor fit uses (`in_fit`), or the capture such a record was made
  from. `consequence` says what changes: for a record, the fit falls back to
  the next accepted fire (named) or, with none left, the planner uses the
  motor file without a fit; for a capture, the record stays and the fit keeps
  using it, but its burn report can no longer be recomputed. Before a
  capture is deleted, a fire record made from it that was saved simulated by
  an older station but whose capture says hardware is stored real, so the
  record no longer needs the capture.
- **Always refused:** an id that is not one of the forms above (ids are
  parsed, never used as paths), anything whose folder is not the real one
  under the data folder (a link), a rolling segment (the ring budget manages
  them), the recording being written now, a capture still being saved (no
  manifest yet) or written (partial or journal files in its folder, its burn
  report being computed, a board SD lead-up download into it), a running
  simulator run. A capture folder is held against a burn report recompute
  from the check to the removal.
- A deleted fire record is remembered (`<data>/fire_archive/deleted.json`,
  `{ids, burn_reports}`, written before the folder is removed and rolled
  back when the removal fails): a shipped seed is not written back at the
  next start, and a later recompute of its capture's burn report does not
  add it again. There is no route to undo that: to let a seed or a
  recompute bring a record back, an administrator removes its id (and its
  burn report id) from that file on the station and restarts.
- **Audit:** every delete request appends one line per item to
  `<data>/data_delete_audit.jsonl` (`at_ms, user, device, kind, id, label,
  bytes, files, result, protected_confirmed, accepted_fire_confirmed,
  detail`), refused requests too (`result` `unauthorized`, `forbidden`,
  `bad_request`, with the items as far as the body could be read). A removal
  writes a `deleting` line first and then `deleted` or `failed`; if the
  `deleting` line cannot be written nothing is removed (`failed`, "the audit
  could not be written"). Each removal is also logged, written to the
  station messages and shown as a notification. `GET /api/data/delete/audit` (administrators):
  `{entries}`, newest first, at most 500.
- `DELETE /api/recordings/{id}` and `POST /api/recordings/{id}/delete` run
  the same checks for one recording (`?protected=1&accepted_fire=1` give the
  confirmations): 200 `{deleted, bytes}`, 404 not found, 400 bad id, 409
  refused or needing a confirmation (`{error, result: plan}`).
  `DELETE /api/sim/runs/{id}` (`?protected=1`) and `POST /api/sim/runs/delete`
  (`{ids, protected}`) run the same checks for simulator runs
  (administrators; they used to need send commands).

## 1000 kg input selection

The DAQ's 1000 kg (thrust) input is a station setting, `kg1000_input`, in
the generic settings catalog next to `kg50_input` (label "1000 kg input",
section `loadcells`, permission `calibration_edit`). Values: `amp1` (CH0
through AMP1) and `p5_differential` (connector P5 pins 3/4, MCP3564R
differential CH4-CH5 at gain 4, the default). The app's control comes from
`GET /api/calibration/inputs` ("Load-cell input settings").

### Default inputs

A new calibration file selects the inputs the DAQ firmware uses on its own:
`kg50_input` `p6_differential` (`DAQ_KG50_INPUT_DEFAULT`) and `kg1000_input`
`p5_differential` (`DAQ_KG1000_INPUT_DEFAULT`; AMP1 is defective). Files
written before that were on `amp2` / `amp1` by default; a file without
either field still reads as `amp2` / `amp1`. The file's
`input_defaults_revision` (1 now; 0 or missing before) says which defaults
it was written under. Loading a revision-0 file moves a cell to its new
default once, only when the file shows nobody chose or used the old input
(`loadcell/input_defaults.rs`):

- it is still on `amp2` / `amp1`;
- it was never switched: no saved profile of the other input in
  `kg50_input_profiles` / `kg1000_profiles` (every switch saves one); for
  the 1000 kg cell also `kg1000_input_stamp_ms` 0 (the selection route
  stamps it) and no archived input profiles. The 50 kg stamp is filled in
  at every load, so it tells nothing;
- it holds no calibration on that input: no points, zero, thermal, noise or
  capture records, only the identity fit of a new file.

A cell calibrated on its old default input keeps that input and its
calibration (an AMP2/AMP1 calibration never applies to P6/P5); select the
new input in Settings to move it. A moved 50 kg selection gets a new
`kg50_input_stamp_ms`, so the DAQ's cached AMP2 value from this station
cannot outrank it. The file is then saved at revision 1 and never examined
again, so a later selection of `amp2` or `amp1` is kept.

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
  So do `POST /api/calibration/mcp_vref` (also refused during a zero capture
  or a recording when the value changes) and the calibration save
  `POST /api/calibration` / `/api/loadcell_calibration`. `POST /api/auto_zero`
  (`send_commands` + `calibration_edit`; refused during fill or the
  countdown) and a `POST /api/fill_targets` that changes only `fill_source`
  (refused during a fill or zero capture; a target change keeps the
  operator admission and is refused with 409 if a target changed meanwhile)
  need no Actions unlock either (docs/backend/settings-access.md). A target
  change, and `POST /api/gse/config`, outside a quiet ground phase need
  `"actions_unlocked": true` in the body (409 without it; the station checks
  its own phase and GSE work, HITL fills and a loaded misfire included). The
  Actions toggle is client-side and the station trusts the flag for it; for
  fill targets it also requires its software buttons on when the layout's
  `fill_targets_require_actions_enabled` asks.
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

## Station site

`GET /api/station/site` (signed in, viewing permission; `no-store`) says where this station is, for clients that place a launch there (FlightForge's "use the ground station's location"). Read-only: it changes nothing and sends nothing.

- `200 {lat, lon, altitude_m, source, time_ms}`. `source` is `gps` while the station's own GPS fix is fresh (not a saved position): `time_ms` is the fix's time in station network time, `altitude_m` its altitude above mean sea level or null when the receiver gives none (2-D fix, or height above the ellipsoid only). Otherwise `configured`: the FC launch site an administrator set (`/api/fc/launch-site`; never the FC's compiled default), `altitude_m` its altitude MSL, `time_ms` when the station answered.
- `404 {site: null, reason}` with neither ("The station has no GPS fix and no launch site is configured (Settings › Positions).").
- Fixtures: `station/site-gps`, `station/site-configured`, `station/site-none`.

The rocket's latest fix stays `GET /api/gps` (viewing permission).

## Signed-in session updates

After the station saves a change to a named account’s roles, permissions, scoped
access, or enabled state, its connected app sessions receive `{"ty":"SessionChanged"}`.
Removing the account also signals its existing app sessions. The hint has no payload.
Only ordinary signed-in sessions, including remembered sessions, for the affected
account subscribe. Anonymous clients, watches and other scoped credentials do not
receive it. An unchanged edit or a failed save sends no hint. Multiple edits can
coalesce before delivery. A client rereads `GET /api/auth/session` using its current
station and login. Periodic refresh and reconnection cover missed hints.

## Disconnected boards

`GET /api/alerts/disconnections` requires viewing permission. It returns `can_acknowledge` for the caller and one row per currently observed board disconnection. A row contains `source`, the station's display `label`, the condition's `authority` and `occurrence_id`, `raised_at_ms`, `message`, `connected: false` and `acknowledgement`. For example, a successful acknowledgement is `{"acknowledged_by":"example-admin","acknowledged_at_ms":12000}`. The acknowledgement is null until an administrator records it. A note counts only in the station run (snapshot `authority`) it was made in: after a station restart a restored outage row has `acknowledgement: null` and alerts until an administrator records it again, and `earlier_acknowledgement` carries the latest note from an earlier run as history only (null if none). Notes saved before runs were recorded count only for the run that raised the occurrence.

After confirmation, an administrator can post `{"authority":"example","occurrence_id":"example-outage","confirm":true}` to the same route. A repeated request returns the original user and time. The station retains a durable audit row for each acknowledged occurrence. Reconnection removes the active row from this view. A later disconnection has its own occurrence. The alert registry, safety conditions and board health are independent of this note. A stale occurrence returns HTTP 409 with `disconnection_changed`. Missing confirmation returns 400 with `confirmation_required`. A signed-in viewer without administrator rights receives 403 with `admin_required`. Each of these replies includes a displayable `reason`.

A newly saved disconnection acknowledgment sends the WebSocket hint `DisconnectionNotesChanged`. Authorized viewers reread `GET /api/alerts/disconnections` for the current board and receipt. Repeating an already recorded acknowledgment preserves its actor and time.

The condition snapshot also supplies `outage_ack_targets`. Each entry identifies the active displayed occurrence and the exact board disconnection an administrator can acknowledge. For example, the target `{"condition_authority":"station-a","condition_occurrence_id":"station-a:4","outage_authority":"station-a","outage_occurrence_id":"station-a:3","source":"VB"}` links two distinct records. A standalone outage links to itself. Match both authority and occurrence, then check the caller's grant and note on the existing disconnections route. Send the outage authority and ID on explicit confirmation. A condition occurrence ID belonging only to the displayed error is refused.

A link requires the station's explicit missing-fresh-reading reason and a current, separately observed outage for the same board. When there is no `board_offline:VB` row (Startup raises none, and a Valve Board never heard since the station started has no outage edge) but the station does not hear the Valve Board, the tank pressure error itself is the outage: its target links to itself, its `cause_id` is `board_offline:VB`, and the disconnections route lists it (source `VB`, the error's message) for an administrator to acknowledge. This covers an error restored from before a restart (`state: "unknown"`, no reading this session): it stays Unknown until a reading proves trust (then it resolves) and is never cleared by the acknowledgement. When the Valve Board is heard again the link ends. During that overlap, the active error's snapshot `cause_id` identifies the board outage; both original condition keys and raw severities remain in `records`. The prioritized list contains the error. On a different reason, reconnection or unknown evidence the link ends, and each remaining active condition has its own cause. An acknowledgment records who reviewed the outage. The active error stays listed, shown as acknowledged; clients stop its attention (blinking) and no longer count it in the status card once acknowledged. A subsequent outage has its own review identity.

Acknowledging only writes the audit row: no command, no change to a condition, a refusal or board health. A safety condition is never hidden by it, also during fill or armed: the acknowledged error stays in `records` (and, while active, in `active_display_occurrence_ids`), shown as acknowledged. Pairs covered: the tank pressure stale-reading error with the Valve Board outage. Not paired (no typed cause links them, so each stays its own row): PT sensor faults and the other PTs, load-cell (DAQ) readings and the DAQ outage, and clock alerts; they come through the legacy alert path, not typed condition keys.

### Boards not connected

`GET /api/alert_conditions` and the `AlertConditions` WebSocket message serve the station's display view of the condition snapshot. A board the station has not heard since this start, or one that went away while nothing needs it, is "not connected" (shown grey on the board and connection views from `GET /api/boards`), not a warning or an error, so the view leaves out the rows that only say that:

- a `board_offline:<B>` row restored from an earlier run (`state: "unknown"`, `authority` not the snapshot's) while board B has not been heard since this station start;
- a `safety_types_not_urgent:<B>` row restored from an earlier run (`state: "unknown"`) while board B has not been heard since this station start;
- the `tank_overpressure_protection_degraded:VB` row while the Valve Board is not connected, when it was restored from an earlier run (`state: "unknown"`) or is active only because the Valve Board's fresh reading is missing. A restored row that mattered before the restart stays listed until the Valve Board has been heard in this run: the journal marks the row `while_needed: true` once it is active while the Valve Board is connected or needed (for example a pressurised tank). A row journaled while it was only "not connected" (or without the mark, as every row written before it existed) stays left out.

The Valve Board is needed, and the row is served as the normal error again, outside the Startup and Idle flight states, while a GSE sequence runs, or while the last valid tank pressure reading of this run was above `TRUST_ZERO_PSI` (30 psi, pressurised). A connected Valve Board whose tank pressure is stale or untrusted, or a sensor fault, is always the error. A Valve Board heard earlier in this run and then lost while nothing needs it keeps its own `board_offline:VB` warning as the one item (no degraded error stacked on it). Left-out rows also leave `outage_ack_targets`, `active_display_occurrence_ids` and `awaiting_evidence`; `complete` is true when nothing else is awaited. A change of board presence advances `revision`, so a view never changes under the same revision.

This is display only. The station keeps every row in its registry and journal; the protection, its refusals (nitrous fill, N2 pressurisation and Supercharge without a trusted tank pressure) and Abort, vent and dump do not read the display view and are unchanged. The refused buttons give the reason when pressed.

A restored row keeps the identity it was raised with: its `authority` (and the `outage_authority` of its self-link) is the earlier session's, not the snapshot's `authority`. Clients match a target against the outage record's own authority. While the station still awaits evidence for a key (`complete: false`, the key in `awaiting_evidence`) and that key already has a `state: "unknown"` record, the record is the one item for that cause; the incomplete snapshot is not a separate warning.

### Safety types not registered as urgent

Each board's `BOARD_HEALTH` word 6 bits 16..23 list optional router services that failed and are retried (`health[].diagnostics.service_faults` in `GET /api/network_topology` and the topology WebSocket message, as display labels). Bits 0..3 are the RF/PB services (time sync, OTA storage, AV-bay underglow, flight-state cache). Bit 4 (word 6 bit 20, firmware `TELEMETRY_SERVICE_SAFETY` 0x10 on GB, DAQ, AB, VB, PB, RF and FC; an FC before its SEDSnet 11.1 build never sets it) means the board's SEDSnet router refused to declare its safety types (ABORT and the commands) urgent; the board keeps running and retries every 5 s. Its label is "Safety message types not registered as urgent (retrying)"; another unknown bit reads "Service N unavailable".

Bit 4 also drives one condition per board for every board (GB, DAQ, AB, VB, PB, RF, FC; not the station, GS), key `safety_types_not_urgent:<B>` (severity `warning`, source the board, for example `safety_types_not_urgent:VB` with message "VB: Safety message types not registered as urgent (retrying)"). A report with the bit set raises it; the next report from that board with the bit clear resolves it ("VB: safety message types registered as urgent"); a clear report never opens a row, and a later set is a new occurrence. A report whose header stamp is older than the last one used for that board is ignored, so a late "set" cannot reopen a cleared row; after a reboot (the report's uptime more than 10 s below the last one) the order starts again. The row keeps its last state while the board is offline (no report can change it); the `board_offline:<B>` condition covers that board's absence. After a station restart, a restored row is `unknown` until its board reports again, and while that board has not been heard since the start it is left out of the display view and of `awaiting_evidence` (see "Boards not connected"). The PB, RF and FC rows are left out in test-fire mode, as for the other AV-bay conditions. It is information only: it sends no command, never raises, blocks or delays ABORT, changes no station or flight state and does not touch the Launch path.

The snapshot holds at most `MAX_KEYS` (26) entries in `evaluated` and in `awaiting_evidence` (every key the station can raise: `board_offline` and `board_abort` for the 8 board names, the 3 station keys and the 7 `safety_types_not_urgent` keys) and at most `2 * 500 + MAX_KEYS` (1026) records. The fixture `alerts/condition-limits` (`{"max_keys", "history_per_severity", "max_records"}`) carries these bounds; clients that refuse larger snapshots test their limits against it.

## Shared alert reviews

Acknowledging or dismissing a condition occurrence applies to every connected viewer. The station stores who did it, when (station time) and for which occurrence, and tells every viewer. A recurrence is a new occurrence with no review, so it alerts again everywhere.

`GET /api/alerts/reviews` requires viewing permission and returns `{"version":1,"can_review":true,"can_review_outages":false,"reviews":[...]}`. `reviews` holds the reviews of the occurrences in the current condition snapshot made in the current station run, each `{"run_authority","authority","occurrence_id","source","action","reviewed_by","reviewed_at_ms"}` with `action` `acknowledge` or `dismiss`. `run_authority` is the snapshot `authority` when the review was saved: after a station restart, reviews from the earlier run are kept as audit history but not listed, so a restored `unknown` row needs a fresh acknowledgement (and keeps its attention until then). `can_review` is true for a signed-in account with the Actions permission (`send_commands`; administrators hold it), the alert acknowledgement permission (one constant in the station, `REVIEW_PERMISSION`, also used by `POST /api/alerts/ack`); a viewer with viewing data alone reads the reviews but gets `can_review: false`, and clients show no Acknowledge or Dismiss for station conditions to it. Anonymous access has no name to record. `can_review_outages` adds the administrator rule of the disconnection note.

`POST /api/alerts/reviews` with `{"authority":"station-a","occurrence_id":"station-a:4","action":"acknowledge","change":3}` records one review of that occurrence's version in the current station run and returns `{"review":{...,"change":3,...}}`. `change` is the record's version counter the client displayed (each record serves `change`; it counts every `state` or `message` change, a repeat does not count, and rows journaled before it existed load as 0). A `change` that is not the record's current one, or a request without `change` (an older client), is refused with 409 `occurrence_changed` ("This alert changed. Check it again before acknowledging.") and stores nothing. A repeat for the same version returns that version's first reviewer and time; each version keeps its own first reviewer as audit. `acknowledge` applies to an `active` or `unknown` occurrence; `dismiss` only to a `resolved` one. Refusals carry `code` and a displayable `reason`: 403 `sign_in_required`; 403 `actions_required` without the Actions permission ("Only accounts with the Actions permission can acknowledge or dismiss alerts for every viewer."); 403 `admin_required` to acknowledge a board outage (`board_offline:` key, or an error whose `cause_id` names one) without administrator rights; 409 `occurrence_changed` for an occurrence not in the current snapshot or a `change` that is missing or not current; 409 `still_active` to dismiss an active or unknown one; 409 `already_resolved` to acknowledge a resolved one; 503 `audit_unavailable`.

A newly saved review sends the WebSocket hint `AlertReviewsChanged`; viewers reread `GET /api/alerts/reviews`. A review is an audit row only: no command, no change to a condition, a refusal, protection or board health. An acknowledged active or unknown condition stays in `records` and in the client lists (the Errors and Warnings tabs), shown as acknowledged (grey), with its attention (blinking) stopped, until its cause clears; only a resolved occurrence can be dismissed from the lists. A review covers the occurrence only at the version it names (`review.change == record.change`; no clock comparison, so a station clock step cannot affect it): after State unknown becomes active or the reason changes, the row counts and blinks again until acknowledged at the new version. Clients count only conditions without a shared acknowledgement (a station review, or a station outage note) in the status card's "Errors: N" and "Warnings: N" (the block hides at 0), and acknowledged items alone do not hold the "Attention" status: it returns to its normal label. A review kept on one device only stops the blinking there; the item stays counted. A recurrence is a new occurrence: counted and blinking again. Board outages linked by `outage_ack_targets` keep their acknowledgement on `POST /api/alerts/disconnections`; clients treat either record as acknowledged. Items about one client's own link (its connection to the station) are never sent here; each client lets its user dismiss them on that device, whatever the account's permissions.

`POST /api/alerts/ack` (`{"warning_timestamp_ms","error_timestamp_ms"}`, the shared "acknowledged through" times of the warning and error history) needs the same Actions permission. Without it the reply is 403 with the plain-text reason "Only accounts with the Actions permission can acknowledge alerts for every viewer." and nothing changes.

## Saved recording video

`GET /api/recordings/{id}/replay/video` reads finalized video segments for one local capture. It requires data-view and stream-management permission. An empty result for a synthetic capture can look like `{"recording":"event.manual.desk.db","start_ms":1000,"end_ms":4000,"clips":[]}`. Each clip describes its source, file, role, size and UTC interval. See [Archived video on the selected replay](media/recording-acceptance.md#archived-video-on-the-selected-replay).

### Recorded event timeline

`GET /api/recordings/{id}/replay/events` requires data-view access on each read. A primary saved capture, including an imported bundle's primary capture, supplies its own recorded alert and message rows. Rolling segments, attachments and composed ranges are outside this index. Events require an actual integer network timestamp and nonblank recorded display text. The response includes no action fields. Missing tables mean the recording has no rows of that kind. An unreadable existing event table returns 422.

The optional inclusive `start_ms` and `end_ms` bounds use network epoch milliseconds. The default page size is 128 and the maximum is 512. A request can set `limit` from 1 to 512. Rows sort by timestamp, then kind (alert before message), then numeric source row ID. IDs are stable within the selected recording and include their source kind. Distinct rows sharing a label and timestamp stay distinct. Labels contain up to 512 characters of recorded text.

For example, an invented saved catalogue might return:

```json
{"recording":"event.manual.gallery.db","events":[{"id":"alert:2","timestamp_ms":100,"kind":"alert","label":"Gallery opened","provenance":"alerts"}],"next":{"after_ms":100,"after_id":"alert:2"}}
```

Request the next page with the same recording and bounds, and the two values from `next`. A saved message has `kind:"message"` and `provenance:"messages"`. A recording with no matching rows, including one whose rows lack network time, returns `{"recording":"event.manual.gallery.db","events":[],"next":null}`. The final page also has `next:null`. Invalid bounds or an incomplete cursor return 400. The endpoint reads archived text and does not infer transitions from telemetry.

## Firmware OTA

Full description: [backend/firmware-update.md](backend/firmware-update.md); routes in
[frontend/api.md](frontend/api.md#firmware-ota-endpoints).

- `GET /api/firmware/targets` (ViewData): per board `update_kinds` (`firmware`, `bootloader`, `full`, each
  `{kind, state, reason}`), `receiver` (the board's last STATUS answer), `receiver_seen_at_ms`, `ota_refusal`.
  Older stations omit these: treat every board as firmware (delta) only.
- `POST /api/firmware/targets/{board}/probe` (SendCommands + FirmwareUpdate): STATUS only.
- `POST /api/firmware/inspect[?board=]` (SendCommands + FirmwareUpdate): what a `.seds` file holds; nothing sent.
- `POST /api/firmware/flash/{board}`: `X-Firmware-Update-Kind` (`auto` default, `firmware`, `bootloader`, `full`),
  `X-Firmware-Accept-Bootloader-Risk: single-copy` for a bootloader on a one-bootloader board.
- Jobs add `update_kind`, `selected_kind`, `protocol`, `app_version`, `bootloader_version`, `notes`, `receiver` and
  the terminal phase `refused` (nothing written).
- OTA is refused (409) outside Startup/Idle, with any launch clock, a pending Launch, a fill/launch sequence (or a
  listed Valve Board that has not reported one), an FC phase past Idle, AB/VB latched in Launch, a board reporting
  Abort, a GSE sequence, turbocharge or cold flow; checked again before every chunk. The app shows the reasons the station gives and never decides availability
  itself.
- While an update runs on the VB or AB, `POST /api/command` answers 409 for that board's operator valve/actuator
  commands and for sequence starts ("`<command>` refused: firmware update `<id>` to the `<board>` is running; ...").
  ABORT, Launch, flight-computer commands and the safe directions always pass; a safe direction to the board or an
  ABORT cancels the update (phase `cancelled`, message with the reason).
- Pico-Fi bridge: on a station with a Pico-Fi link the targets list ends with a `PICOFI` entry (none without a link;
  unavailable, with `unavailable_reason`, when more than one is open; `workflow` `picofi_bridge`, `artifact_kind`
  `picofi_bundle`, `discovered` = bridge session up, `picofi: {link, connected, status, status_seen_at_ms, link_hold}`).
  `POST /api/firmware/flash/PICOFI` takes a signed `.pfw` (job ends in the new phase `staged`; jobs carry `picofi`,
  the Pico's last answer). `POST /api/firmware/targets/PICOFI/install` (200 with the job, 409 refused, 502 no reply),
  `/abort`, `/confirm`; `/probe` answers `{board, picofi, status_seen_at_ms}`. Upload, probe and Install are refused
  exactly when board OTA is (same check). Install takes the fill link down for the swap; the app shows an explicit
  Install control and the station's message, and never installs by itself. Before INSTALL every VB and AB in the
  topology or heard this session must confirm by its own state that it is at rest (the link hold: one byte 18 in
  `VALVE_COMMAND`/`ACTUATOR_COMMAND`, answer `UMBILICAL_STATUS` `[18, code]`; at rest the boards do not trip on link
  loss anyway, so it changes no board rule) and Install goes only once every one holds; otherwise 409 with the
  board's reason (also for such a board not heard for 12 s, one the topology has no route to, or a station without
  the hardware command router).
  `link_hold` lists the boards' last hold reports `{board, state, code, reason, reported_at_ms, expires_at_ms,
  active}` ([backend/link-hold.md](backend/link-hold.md)).

## Launch weather

Full description: [launch-weather.md](launch-weather.md). Advisory only: it feeds predictions, never Launch, ABORT, valves or commands.

- `GET /api/launch_weather` (ViewData, `no-store`): `{plan, revision, updated_at_ms, updated_by, weather, label, age_s, places, saved_sites, provider_enabled, rules, limits, advisory, can_edit, edit_permission, now_ms}`.
  - `plan` is null or `{time, time_zone?, site, overrides}`: `time` RFC 3339 with its offset; `site` either `{saved}` (one of `saved_sites`: `launch_site`, `pad`, `ground_station`, `rocket`) or `{latitude, longitude, altitude_m}`; `overrides` `{temperature_c, pressure_psia, wind_m_s, wind_from_deg, relative_humidity_pct}`, each null or a typed value that wins.
  - `weather` is null (no plan) or `{plan, launch_time_ms, hour_utc, place, altitude_m, endpoint, service, model, valid_time, model_run_ms, fetched_ms, checked_ms, status, note, request, conditions, wind_profile, wind_profile_note, advisory}`. `endpoint` is `forecast`, `archive` or null (none asked). `status` is one of `fetched`, `cached`, `stale_cache`, `offline`, `failed`, `disabled`, `out_of_range`, `pending`; only the first three carry the service's values, the rest fly the typed values over the standard atmosphere and say why in `note` (plain text, show as sent). `request` is the exact URL sent (coordinates, altitude and hour only).
  - `conditions` (FlightForge's `conditions` block): `place {latitude, longitude, name?, source, accuracy_m?, time}`, `altitude_m`, `pressure_psia` (always the pressure at the site), `temperature_c`, `wind_m_s`, `wind_from_deg`, `relative_humidity_pct`, `wind_gust_m_s`; each value `{value, source, from?, time, fetched?}`, absent when unknown. `source` names: `typed`, `map`, `device`, `saved_site`, `ground_station`, `rocket`, `launch_site`, `other_station`, `station`, `elevation_service`, `weather_service`, `standard_atmosphere`.
  - `wind_profile`: levels above the site, ascending, `{height_agl_m, pressure_hpa?, speed_m_s, from_deg, temperature_c?}`; `wind_profile_note` says what it holds and how the wind between and above is found.
  - `label`: one line naming the source, hour and fetch age. `age_s`: seconds since the fetch.
  - `rules`: `{service, forecast_url, archive_url, archive_after_days, forecast_days_ahead, forecast_cache_s, position_rounding_deg, pressure_levels_hpa, sent}`. `limits`: `[min, max]` of each typed value and of `altitude_m`.
  - `can_edit` true with `simulator_settings` (or command permission); viewers get the same view read-only.
- `PUT /api/launch_weather` (`simulator_settings`): `{expected_revision, plan}` (`plan` null clears it). Resolves the plan at once (cache, else the service when the weather provider source is on) and answers the view. 400 with `{error}` for an invalid plan (no offset, unknown saved place, place without altitude, value out of range), 409 with `{error, current}` for a stale revision, 403 without the permission.
- `GET /api/launch_weather/places` (ViewData, `no-store`), also read by FlightForge's GS client: `{now_ms, launch_site, pad, ground_station, rocket}`.
  - `launch_site` `{label, latitude, longitude, altitude_m, configured}` (the configured FC launch site, else its compiled default).
  - `pad` null or `{label, latitude, longitude, altitude_m, accuracy_m}` (the saved pad).
  - `ground_station` and `rocket` null or `{label, latitude, longitude, altitude_m, altitude_reference, reported_altitude_m, accuracy_m, age_ms, time_ms, stale, manual, source}`: `altitude_m` is the ground altitude above mean sea level when the fix gives one (else null; `reported_altitude_m` is the fix's own with its `altitude_reference`), `time_ms` the fix's time in station network time. `rocket` is the latest live GPS fix only, never the manual rocket position. The station position is the live GPS fix, else the saved one (`manual: true`).

## Simulation progress

Every simulation the station computes reports live progress: the Simulator's
runs (`/api/sim/runs`, with the landing dispersion's flights), FlightForge
tasks through the station's adapter (Refine) and the planner's Flight setup
solve. `GET /api/sim/progress` (view data) serves the snapshot, and the
WebSocket pushes the same route as a pushed status resource
(`ResourceSnapshot` when a connection opens, then a `Resource` frame when it
changes, sampled every 250 ms and sent only when it differs; only to
sessions with view data). A page that reconnects gets the snapshot again with
the connection. Progress-only changes of one task count at most every 200 ms.

```json
{"ty": "Resource", "data": {"path": "/api/sim/progress", "status": 200, "body": {
  "format": "gs26.sim_progress", "seq": 42,
  "tasks": [{"id": "run:sim-1767225600000-0a1b2c3d", "source": "sim_run", "kind": "flight",
             "label": "Flight 8.20 kg", "state": "running", "stage": "Landing dispersion",
             "done": 23, "total": 50, "unit": "flights", "fraction": 0.33,
             "started_ms": 1767225600000, "updated_ms": 1767225604100, "ended_ms": null,
             "eta_s": 8.3, "cancellable": true, "error": null, "result": null, "by": "operator"}],
  "revisions": {"runs": 7, "recordings": 3, "refined": 1, "targets": 0, "flight_setup": 0}}}}
```

- `source`: `sim_run`, `flightforge` or `planner`. `kind`: `flight`,
  `ground_test`, `refine`, `manual_refine`, `flight_setup`.
- `state`: `queued`, `running`, `finished`, `failed`, `cancelled` or
  `interrupted` (the station or FlightForge restarted during it). `stage` is
  plain words; `error` is the reason of a failure, cancel or interruption.
- `done`/`total`/`unit` when the work counts parts (FlightForge's own counts
  pass through); `fraction` 0-1 when known (it never goes back); `eta_s`
  the seconds left at `updated_ms`, only once 5 % is done and a second has
  passed. Times are station (network) time: clients show the elapsed time
  against their estimate of the station's clock.
- `result` of a finished task: `{kind: "sim_run" | "refine" | "flight_setup", id}`.
- Ended tasks stay listed 15 minutes (at most 8), so a reconnecting page
  still shows how a run ended.
- `revisions` count changes of the lists the Simulator pages show (runs;
  recordings: a capture saved, a fire archived, a recording deleted; refined
  values; planning targets; the Flight setup result). A page re-reads a list
  when its count moves: no polling, no manual refresh.

`POST /api/sim/progress/{id}/cancel` (send commands, as starting one) stops a
task that has `cancellable: true` (a Simulator run: as `POST
/api/sim/runs/{id}/stop`; a FlightForge task: `task.cancel`). 409 with the
reason when it has ended or cannot be stopped (the planner's solve ends by
itself in seconds); 404 for an unknown id. Nothing here sends a command or
changes the station.

## Simulator: Flight setup, Targets, Compare, Refine

Planning and comparison pages of the Simulator ([simulator runs](simulator-runs.md),
[FlightForge worker](flightforge-worker.md)). None of them sends a board
command or changes the station's operational settings; the lists they show
are re-read when `/api/sim/progress` `revisions` move.

| Route | Answer | Who |
| --- | --- | --- |
| `GET /api/sim/targets` | `{format:"gs26.sim_targets", label, planning:{fill_mass_kg, pressure_psi, source:"manual"\|"flight_setup", set_ms, by}\|null, operational:{fill_mass_kg, pressure_psi}, note, limits}`; `operational` is the station's nitrous fill target, shown read-only | view data |
| `PUT /api/sim/targets` `{fill_mass_kg, pressure_psi, source?}`, `DELETE` | the same document; writes only `<data>/sim_runs/planning_targets.json` (never `config/fill_targets.json`) | send commands |
| `GET /api/sim/flight_setup` | `{format:"gs26.sim_flight_setup", label, result:{id, computed_ms, by, vehicle, solution:{status, target_apogee_m, fill_mass_kg, supercharge_psi, apogee_m, apogee_band_m, apogee_band_confidence, max_achievable_apogee_m, min_achievable_apogee_m, rail_exit_mps, max_mach, time_to_apogee_s, burnout_s, drift_m, drift_bearing_deg, impulse_ns, warnings}}\|null, running, limits, note}` | view data |
| `POST /api/sim/flight_setup` `{target_apogee_m}` | 202 `{task}` (progress `planner:<ms>`); 409 while one runs | send commands |
| `GET /api/sim/compare?kind=flight\|fire&runs=&recordings=&fires=` | `{format:"gs26.sim_compare", kind, quantity, unit, aligned_on:"liftoff"\|"ignition", reference, series:[{id, source:"sim_run"\|"recording"\|"fire", label, simulated, points:[[t_s, value]]}], rows:[{key, label, quantity, values:[{series, value, delta, pct}]}], warnings}`; at most 6 series, 400 points each | view data |
| `GET /api/flightforge/worker` | `{format:"gs26.flightforge_worker", running, program, api, commit, capabilities, reason, features:[{id, label, needs_api, needs_capabilities, available, reason}]}` | view data |
| `GET /api/flightforge/refines`, `GET /api/flightforge/refines/{id}` | the list `{format:"gs26.flightforge_refines", label, refines:[record without curves], refined, limits}`; a record `{format:"gs26.flightforge_refine", id, label, simulated, created_ms, by, run_id, run_name, recording_id, recording_label, fit, basis:"coupled"\|"pad_curve", basis_reason, state, error, ended_ms, vehicle_start, program, result:{fitted:{cd_scale?, dry_mass_kg?: {value, sigma, start, at_limit}}, correlation, quality, curves:{time_s, measured_m, before_m, after_m}, warnings}\|null, manual:[{cd_scale, dry_mass_kg, rms_m, apogee_m, measured_apogee_m, window_s, curve:{time_s, measured_m, sim_m}, at_ms}]}` | view data |
| `POST /api/flightforge/refines` `{recording_id, run_id, fit?}` | 202 and the running record (progress `ff:<id>`, cancellable); 503 with the reason when the worker lacks the feature | send commands |
| `POST /api/flightforge/refines/{id}/manual` `{cd_scale?, dry_mass_kg?}` | 202 `{task}`; the try is appended to `manual` | send commands |
| `GET /api/flightforge/flights`, `GET /api/flightforge/flights/{id}` | the list `{format:"gs26.flightforge_flights", label, flights:[record without curves and track]}`; a record `{format:"gs26.flightforge_flight", id, label, simulated, created_ms, by, run_id, run_name, basis:"coupled"\|"pad_curve", basis_reason, nozzle_flow, program, state, error, ended_ms, result:{basis, basis_reason, apogee_m, coupled:{passes, converged, model, last_change_m, tolerance_m, nozzle_flow, tries}\|null, impulse_ns, pad_impulse_ns, impulse_gain_ns, impulse_gain_percent, peak_thrust_n, pad_peak_thrust_n, curves, track:{time_s, altitude_m}, model, warnings, figures:[{key, label, value, unit, low, high}], phases:[{name, label, from_s, to_s}], events, weather, notes, flight_model, landing:{lat_deg, lon_deg, east_m, north_m, distance_m, bearing_deg, pad}\|null, ground_track:[[lat, lon]], answer, limits, tries}\|null, request:{thrust_from, goal, refined_vehicle, vehicle, rail, weather, weather_label, conditions, wind_profile_levels, nozzle_flow, notes}}` (fixture `sim/ff-new-flight`) | view data |
| `GET /api/flightforge/flight_form?run_id=` | FlightForge's New flight for a finished flight run (fixture `sim/ff-new-flight-form`): `{format:"gs26.flightforge_flight_form", run, error, thrust_from, goal, target:{fields, solve_for}, vehicle:{refined, fields, refined_fields, blank}, launch:{rail, weather:{default, choices:[{id, label, available, reason, label_detail, place, fields, wind_profile_levels}]}, typed_rule}, nozzle_flow, advisory}`. Each choice is `{id, label, available, reason}` (show the reason on an off choice); each field `{id, label, unit, min, max, value, source}` (null value: FlightForge's own) | view data |
| `POST /api/flightforge/flights` `{run_id, name?, thrust_from?:"motor_package"\|"saved_run", goal?:"fly"\|"target", target_apogee_m?, tolerance_m?, solve_for?:"fill"\|"nitrogen"\|"both", refined_vehicle?:"rocket"\|"refined", vehicle?:{field: number}, rail?:{field: number}, weather?:"launch_weather"\|"station"\|"standard", typed?:{field: number}, nozzle_flow?}` | 202 and the running record (progress `ff:<id>`, kind `coupled_flight`, result kind `ff_flight`); 400 `{error}` with the field's label for an option out of range or off. Every option may be left out: the form's defaults fly | send commands |
| `GET /api/flightforge/motor_refines`, `GET /api/flightforge/motor_refines/{id}` | `{format:"gs26.flightforge_motor_refines", label, factors:[{id, label}], motors:[name], records}`; a record `{format:"gs26.flightforge_motor_refine", id, simulated, created_ms, by, motor, values, fire, state, error, ended_ms, result:{by_hand, comparison, factors, curves, run_inputs, conditions, warnings}\|null}` | view data |
| `POST /api/flightforge/motor_refines` `{motor, values:{factor: number}, fire?}` | 202 and the running record (progress kind `manual_motor_refine`, result kind `motor_refine`); 503 below worker API 1.9 | send commands |
| `DELETE /api/flightforge/refines/{id}` | `{deleted:[id]}` | administrator |
| `GET /api/flightforge/refined`, `PUT` `{refine_id, method:"fit"\|"manual", manual_index?}`, `DELETE` | `{format:"gs26.flightforge_refined", refined:{label:"refined", cd_scale, dry_mass_kg, cd_scale_sigma, dry_mass_sigma_kg, refine_id, method, recording_id, set_ms, by}\|null}` | view data; PUT/DELETE send commands |

The Simulator's catalog `defaults` add `fill_kg` and `planning_targets` (the
planning targets, when set; `supercharge_psi` then follows them), and each
run's list row adds `preview` `{x_s:[seconds from ignition], y:[values], kind:"thrust_n"\|"altitude_m"}`,
the same shape as the fire and flight list previews (thrust in N for a ground test, altitude in m
for a flight; about 40 points, the peak and the end kept; null below two points) for the Motors
and Flight grids.

## Station parameters with named values

Full description: [station-parameters.md](backend/station-parameters.md).

- A row of `GET /api/station/parameters` may add `control` and `choices`
  (absent on plain number rows). `"control":"boolean"`: an on/off switch,
  an `integer` 0-1 with exactly two `choices` `[{value, label}]`; show a
  switch, not a number field, and write the chosen `value` as before with
  `PUT /api/station/parameters`. More than three named values would be a
  select (the settings select rule).
- Rows `stream_voice_levelling` (section `network`, group "Stream audio",
  boolean, default 1 = On) and `stream_voice_level_dbfs` (number, -30 to
  -12 dBFS, default -20): stream voice levelling
  ([crew-voice.md](backend/crew-voice.md#stream-voice-levelling)). The
  stream's audio frames (`/api/media-assets/program/audio`) keep their
  shape; only their levels change.

## ABORT always offered

Field in [frontend/api.md](frontend/api.md) (`GET /api/action_policy`).

- In every served action policy (HTTP and the `ActionPolicy` WebSocket message) the `Abort`
  control is present, `enabled: true`, with no `disabled_reason`, `attempt_message` or
  `confirm`, whatever the phase, mode, locks, interlocks, boards, key/software switches or
  link. Applied last to the primary's policy, an RRLS takeover and an RRLS mirror of the
  primary (stale or absent included) (`sequences::offer_abort`).
- The station never refuses a manual Abort from an account allowed to send it: the primary
  retains it before any policy gate (202 "manual Abort intent retained"), an RRLS keeps its
  own stop and forwards it to the primary. Clients never grey ABORT and hide it only for
  accounts whose `allowed_commands` exclude it (Rylan, 2026-12-29).
- Anonymous Abort on an RRLS (Rylan, 2026-12-30): when the station's anonymous command access
  allows `Abort` (`anonymous.send_commands` and `anonymous_command_access`, the primary's own
  setting and rule), an RRLS admits an anonymous or unnamed session's Abort (202) as the
  primary does, keeps its stop and forwards it under the reserved actor `(anonymous)`; the
  primary runs it only under its own anonymous access. Admission, a refusal (RRLS, at most
  one warning per 10 s with a count) and a primary refusal (with its reason) raise operator
  warnings (information only). An admitted manual Abort's forward, anonymous or named (Rylan,
  2026-12-31), is never re-checked on the RRLS; the primary still authorizes it on receipt.
  Other named requests are re-checked before each copy as before. A named and an anonymous
  Abort are never sent at the same time: the named one is sent and the anonymous one is held,
  resuming (restamped, full reply window) if the primary refuses the named one (Denied). The
  primary may then see a second manual ABORT press, which is harmless (it adds an intent
  epoch). `GET /api/rrls/control` (and `command_proxy` in the session status) has an optional
  `held` request status: phase `held_behind_named_abort` while held, `discarded` (with a text to
  check the primary and press ABORT again) when the named Abort ended unaccepted without a
  refusal, e.g. outcome unknown; the named request's `last` text then mentions the discarded
  press. Absent otherwise. Anonymous command
  permission off: 401 before admission, no warning. Permission on but Abort not allowed: 403
  and the warning. Unnamed session: 403. Other anonymous commands are unchanged.
  The username `(anonymous)` is reserved in any case: `POST /api/admin/users/create` and the
  account save refuse it (400), and a `users.json` entry with it is skipped at load. Full description:
  [backend/rrls.md](backend/rrls.md) ("Anonymous Abort"); tests
  `backend/src/command_proxy/anonymous_abort_tests.rs`.
- Test: `backend/src/sequences/abort_offered_tests.rs` (phases, fill steps, switches, modes,
  launch lock, fill safety locks, board aborts, missing boards, HITL interlocks, HTFP) and
  `primary_mirror/tests.rs` `an_rrls_always_offers_abort`.

## HITL valve warning on an RRLS

Full description: [backend/rrls.md](backend/rrls.md) ("Requests through the primary station");
field in [frontend/api.md](frontend/api.md) (`GET /api/action_policy`).

- `hitl_launch_reset` (`{message, launch_seen_utc_ms, commands}`) is in an RRLS's action policy
  exactly when its primary's policy has it, with the primary's `launch_seen_utc_ms`; the app
  treats it as on a primary (notice, post-press alert). The RRLS never computes it.
- Kept while the primary's observation is cached, also when stale; absent with no primary
  observation and during RRLS takeover.
- Display only: no command, enable, admission or takeover change. Carried in the observation
  the RRLS already fetches (six bytes, only while the warning is on); no new request.
- Update both stations together: an older RRLS rejects the 95-byte observation, so while the
  warning is on its primary view goes stale (controls disabled, Launch readiness "Update both
  stations"). Fails closed; ABORT does not depend on it.

## Valves and igniter locked during launch

Full description: [backend/gse-sequences.md](backend/gse-sequences.md#locked-during-launch).

- From the accepted Launch press until the launch ends, `GET /api/action_policy` serves the
  controls `Dump`, `NormallyOpen`, `Pilot`, `Igniter`, `IgniterSequence`, `Nitrogen`,
  `NitrogenClose`, `Nitrous` and `NitrousClose` with `enabled: false` and `disabled_reason`
  "Locked during launch: only ABORT works". No new field: the app shows the disabled control
  with its reason, as for any other state that makes a control unavailable.
- Over the same window `StartFill`, `ContinueFillSequence`, `NitrogenTest`, `ValveSelfTest`,
  `Turbocharge`, `StartFillDumpTest` and `OpenDumpForTest` are served with `enabled: false`
  and `disabled_reason` "Locked during launch: no sequence starts until the launch ends
  (Cancel, Pause and ABORT still work)", and refused. Auto cold flow too:
  the GSE status's `cold_flow` serves `start_available: false` with that `reason`, the cold
  flow's Resume control and its `release` control (below) are served unavailable with
  it, the run's `cold_flow_release_allowed` is served `false` with the reason at the end
  of its `message`, and `POST /api/gse/cold-flow/start`,
  Resume and `POST /api/gse/cold-flow/release` answer 409 with it. `CancelFill`,
  `PauseFill`, `EndFillDumpTest`, the cold flow's Cancel and Pause, and `Abort` stay
  available.
- `sequence_progress.controls[].release` (in `GET /api/gse/status`, also pushed as that resource:
  `sequence_progress`): optional object `{ "allowed": bool, "reason": string | null }`,
  the same shape as `pause`, `resume` and `cancel`. It is served only on the Auto cold
  flow run's controls while that run awaits its release (phase AwaitingRelease) and is
  omitted otherwise (absent, never `null`), so older clients ignore it. `allowed: true`
  means opening PILOT/main (`POST /api/gse/cold-flow/release`) is available now, and
  `reason` is then `null`. With `allowed: false`, `reason` says why: the launch lock's
  text during a launch, otherwise the run's common refusal (station block, admission
  changed, reporting gap). Clients show Release disabled with that reason whenever the
  field is present and not allowed.
- The station refuses those commands meanwhile (HTTP 403 or 409 with the reason in the body,
  and a notification); `Abort` is never locked. The policy is broadcast again when the lock
  begins and when it ends. An ABORT ends the lock at once, and it stays ended for that
  Launch even after the ABORT is cleared.

## Clean OBS source

Stream managers and administrators (`can_manage_stream`) manage one durable, read-only source for the current Programme, separate from the signed-in Program and Preview monitors. A fresh station has no source key. The key ID is a public revision identifier; the station keeps only a SHA-256 digest of the credential, in its authentication database (`media_obs_key`), so the key survives a restart and is never readable again.

| Request | Body | Success |
| --- | --- | --- |
| `GET /api/studio/obs-key` | None | `200 {"key_id":null}` or `{"key_id":"<ID>"}`. Never carries the credential. |
| `POST /api/studio/obs-key` | `{}` | Creates the first key: `201 {"key_id","program_url"}`. |
| `POST /api/studio/obs-key` | `{"replace_key_id":"<current ID>"}` | Replaces that key: `201` with the new ID and URL. |
| `DELETE /api/studio/obs-key/{key_id}` | None | Revokes that key: `200 {"key_id":null}`. |

The key ID is a separate random value (22 characters of `A–Z a–z 0–9 _ -`); it reveals nothing about the credential. The app resolves the relative `program_url` against the station origin; its shape is `/api/media-assets/program?clean=1&ticket=obs1.<secret>`. Only the creation or replacement reply contains it, once. Replies use `Cache-Control: no-store` and `Referrer-Policy: no-referrer`; the station does not log it. Keep the URL out of application logs, backups, screenshots and notifications. If the reply is lost, refresh the status and replace the displayed key to get a new URL.

A stale create, replacement or revocation gets HTTP 409 `{"code":"obs_key_changed","reason":"The OBS source key changed. Refresh its status.","error":"…"}`. Other codes: `stream_manager_required` (401 without a session, 403 for a viewer), `obs_key_request_invalid` (unknown fields, bad JSON), `obs_key_generation_failed`, `obs_key_store_unavailable`, `obs_key_invalid` (401: a wrong, revoked or replaced key) and `obs_programme_only` (403). Display the station's `reason`.

What the key opens: the programme page, its state, audio and vehicle geometry (`/api/media-assets/program{,/state,/audio,/vehicle-geometry}`), exactly as an audience viewer sees them. `scene=` and `source=` (Preview and single sources) need a manager's session and are refused with `obs_programme_only`. Only the programme state hands the source child tickets (`obsc1.`), each bound to the key and to one camera (`/api/media-assets/hls/{id}/…`) or one replay clip (`/api/media-assets/replay/{session}/{id}/…`) that the programme shows. While the state keeps choosing that media it hands out the same child (a stable URL keeps the page's player running) and extends it to 120 s from that read. A playlist only repeats the child it was opened with and never mints or extends one. A state read ends the key's children for media the programme no longer shows at once; if the page stops reading the state, its children lapse within 120 s. A child ticket opens nothing else; the station compares child and session media ticket ids in constant time. The key itself is no session: it is refused as a Bearer token and on every other route. Replacing or revoking the key ends the old URL and all its child tickets at the next request; media already buffered in OBS can still play out. Creating, replacing or opening a source never starts provider publishing.

Not yet open to the key: the saved-flight scene (`/api/media-assets/recorded-vehicle/*`), which still needs a signed-in ticket. See the [media access guide](media/access-and-broadcast.md) and the [programme output plan](media/programme-output-plan.md).

## Radio link statistics: link version

Full description: [radio-link-stats.md](backend/radio-link-stats.md) and
[radio-slot-grid.md](backend/radio-slot-grid.md) "Link version 2".

- `GET /api/radio/link_stats` `mesh` adds `link_version` (`"v1"` by default,
  `"v2"` with the link version 2 RFD profile), `abort_pair_budget_bytes`
  (120 on v1, 248 on v2), `rrls_slot_bytes` (88, 200) and `size_refusals`
  (writes dropped because no window of the radio link can carry them, each
  counted once; v2 only). `turn_period_ms` and the window fields follow the version (v2: 250,
  station 106 to 200, alone 259, RRLS 191 to 255). Contract fixture:
  `backend/tests/contract-fixtures/radio/link-stats.json`.
