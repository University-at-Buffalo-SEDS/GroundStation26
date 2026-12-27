# Always-on recording and event captures

The station records all the time. There is no start, pause or stop button:
the recording cannot be turned off, so data cannot be lost by forgetting to
press it. The important parts are saved separately so they are easy to find.

## Layout on the station

```
data/
  recordings/
    settings.json                 ring size, pre/post-roll, auto-capture switches
    rolling/
      segment_<UTC stamp>.db      the rolling ring (oldest deleted first)
      current-segment             the name of the segment being written
    events/
      pending-captures.json       captures still recording (survives restarts)
      launch/<stamp>_<label>/     recording.db + manifest.json (+ SD attachments)
      hitl/  abort/  fill/  nitrogen_test/  valve_self_test/  turbocharge/
      cold_flow/  igniter/  ground_test/  daq_dac/  manual/
  groundstation_recording_*.db    legacy session recordings (still listed)
```

On the Pi the `data/` directory is the Docker volume `./data:/app/data`.

## The rolling ring

* The DB actor opens a new SQLite segment at start-up and writes every row
  into it (the same schema as the legacy session files). When a segment passes
  its size (default 64 MB) it is checkpointed, closed (`journal_mode=DELETE`)
  and the next one opens.
* The ring's budget is **50 GB or the disk minus a reserve, whichever is
  smaller**: `min(ring_budget_mb, ring size + free disk - reserve_free_mb)`.
  The reserve (default 8 GB, never below the warning threshold) keeps room
  for event captures, board SD attachments and the OS. When the ring passes
  its budget the oldest closed segments are deleted, oldest first, never the
  active segment and never a segment a pending capture still needs (its
  pre-roll is pinned). `/api/recordings/store` reports the configured
  ceiling (`budget_bytes`) and the budget applied now
  (`effective_budget_bytes`).
* Segment files rather than one large ring file: a closed segment is a
  finished, crash-safe SQLite file; deleting the oldest is one `unlink` (no
  `DELETE`/`VACUUM` on a live file, no write amplification on the SD card);
  a crash can only affect the open segment, whose WAL is recovered at start-up;
  and every existing reader (CSV, report studio, replay, SD import) opens a
  segment like any recording.
* Each new segment starts with the station-mode rows and the latest
  calibration of every sensor, so a segment (and a capture cut from it) is
  self-contained.
* A restart resumes the ring: segments are rediscovered from their names
  (`segment_<UTC stamp>.db`), journals are recovered, and a new segment opens.
* `current-segment` names the segment being written, rewritten (temporary
  file, flush, rename, folder flush) as each segment opens; if it cannot be
  replaced it is removed, so it never names an older segment; it is removed
  too when a new segment's start rows cannot be written. The FC post-launch
  hold seed reads it to find the segment written last without a clock
  ([../system/mission-phases.md](../system/mission-phases.md)).
* Every segment starts with an `fc_phase_report` row, in every station mode
  (the FC's phase, a hold carried, or an alive row), with an alive row every
  5 s after it while nothing else is written.
* Station start can take up to 15 s longer when the seed scans the ring
  (newest first, stopping at the first evidence): only with no pointer (the
  first start after the update that added it, or after a segment's start
  rows failed) or when the segment it names has no FC rows (written by an
  earlier build). Otherwise the seed reads one segment, at most 1.5 s.
* "Reset" of the live history opens a fresh segment instead of deleting rows.

## Event captures

A capture is cut out of the ring (so its pre-roll exists even though the event
started later) into its own folder with a `manifest.json`: event type, label,
event start/end, capture window, pre/post-roll, station mode, backend version,
operator, result, row counts, source segments and whether the ring still held
the full pre-roll. Captures are not counted in the ring budget and are never
deleted automatically; administrators can delete them on the Recordings page.

The copy uses a separate SQLite connection that `ATTACH`es each segment; WAL
readers see only committed rows and never block the writer, so copying while
the ring keeps writing is safe. A copy interrupted by a crash leaves a folder
without a manifest; it is removed at start-up and the capture is retried.

| Event | Starts | Ends | Pre-roll | Post-roll | Max |
| --- | --- | --- | --- | --- | --- |
| launch (`hitl` in HITL mode) | FLIGHT_STATE Launch / in flight; with no flight state, the countdown (below); in HITL, the accepted Launch press (below) | Landed, Recovery, Aborted or Idle; countdown- or press-opened: T-clock reset, Aborted, Landed, Recovery or T0 + 5 min (a press with no countdown: launch reset, or press + 10 s + 5 min) | 10 min (HITL 5 min) | 5 min (HITL 2 min) | 2 h |
| abort | FLIGHT_STATE Aborted | leaving Aborted | 5 min | 5 min | 1 h |
| fill, nitrogen_test, valve_self_test, turbocharge, cold_flow, igniter | a sequence run is accepted | its terminal result (passed, failed, cancelled, interrupted) | 2 min (valve self-test 1 min) | 2 min (cold flow 3 min) | 6 h fill, 2 h, 1 h |
| ground_test | integrated ground test active | IGT exited | 2 min | 2 min | 8 h |
| fill_dump_test | a fill and dump test Start is accepted | its final state (empty, ended, cancelled, failed, timed out, interrupted) | 2 min | 2 min | 6 h |
| daq_dac | DAQ DAC validation sweep starts | sweep result | 30 s | 30 s | 2 h |
| manual | **Save protected capture** on the Recordings page | immediately | chosen (default 2 min) | 0 | 1 h |

### Launches with no flight state

The launch capture normally opens on a FLIGHT_STATE row of Launch or later:
the station's own (every mode but HITL publishes FLIGHT_STATE Launch when it
accepts Launch, which moves the station's state and starts the T- clock) or
the Flight Computer's. A HITL run, or any launch with no Flight Computer and no
station FLIGHT_STATE Launch, has neither, so the station's launch clock opens
it instead (`recording_store::observe_launch_clock`, recording only; the
clock, Launch and Abort behave exactly as before):

* **Opens** when the clock leaves idle (T-, the station's Launch accepted),
  with no launch capture open, the station not already following a flight
  state (its state Launch or later, Landed, Recovery or Aborted), and no
  Flight Computer heard within the board-seen timeout (12 s, the board status
  table). An FC on the network reports Launch itself; if it still has not by
  T+ (ignition) the capture opens then. Same kind (`hitl` in HITL mode), key,
  pre-roll, post-roll and maximum as a flight-state capture, so the 10 min
  lead-up is in it. Manifest `details`: `"trigger": "launch_clock"`, the clock
  (`launch_clock`) and its T0 (`launch_clock_t0_ms`), plus the applied
  apogee plan.
* **No duplicate.** A later FC or station FLIGHT_STATE Launch finds it open
  and joins it.
* **Ends** (and is saved, never discarded, like an aborted launch's capture)
  when the T-clock is reset (also part of Reset all boards): "Countdown
  cancelled before T0" if that happens before T0, else "Launch clock reset";
  on an Aborted, Landed or Recovery row as any launch capture; or, when
  nothing ends it, 5 minutes after the clock's T0 ("5 minutes after T0 (no
  flight state to end it)", checked every second by the capture task). The
  last case covers a HITL run with no Valve Board: its clock goes T- but never
  T+ (only the Valve Board's pilot-open report moves it) and stays T- until a
  T-clock reset, also across a restart. Idle and Startup rows do not end it
  (there is no flight state to return to idle). The post-roll follows each
  end.
* After a restart a resumed countdown-opened capture ends at once if the
  clock is idle by then, else continues under the same rules.

### HITL runs: captured from the Launch press

A HITL run publishes no station FLIGHT_STATE Launch, and its launch clock
starts only when the Valve Board reports its sequence started (at once only
with no Valve Board on the network). So the HITL capture also opens on the
press itself (`recording_store::observe_launch_press`, recording only: it is
called after the Launch was accepted and its packets taken, and changes
nothing in the Launch command, its interlocks, valve or Abort handling, and
sends nothing):

* **Opens** at the accepted Launch press (immediate or held behind the
  loadcell zero, sent to the Valve Board alone or to the FC and Valve Board),
  in HITL mode only, unless a launch capture is already open (then the press
  joins it and leaves it as it was). FC on the network or not. Kind `hitl`,
  key, pre-roll, post-roll and maximum as any HITL capture. Manifest
  `details`: `"trigger": "launch_press"`, `launch_pressed_ms` and the applied
  apogee plan.
* **No duplicate.** The countdown, T+ and any FC FLIGHT_STATE find it open and
  join it; the first clock and its T0 are added to its `details`
  (`launch_clock`, `launch_clock_t0_ms`), as a countdown-opened capture has.
* **Ends** as a countdown-opened capture once its countdown ran (T-clock reset,
  Aborted, Landed, Recovery, T0 + 5 min). While the clock is still idle, Idle
  and Startup rows keep it; it ends when the launch is reset (the launch latch
  cleared, as Reset all boards does): "Launch reset before the countdown
  started", or, if no countdown ever follows, 10 s + 5 min after the press:
  "No countdown followed the Launch press". After a restart with the clock
  idle it ends at once.
* It is an ordinary `hitl` capture: board SD launch files, uploads and the
  burn report attach to it exactly as to a countdown- or flight-state-opened
  one. Every other station mode is unchanged: the press opens nothing there.

Every value, and whether each event is captured automatically, is set by an
administrator on the Recordings page (`PUT`/`POST /api/recordings/settings`).
Run-keyed captures (sequences, DAC sweeps, manual) that were open when the
station restarted end at the last row before the restart with the result
"Interrupted"; launch, abort and ground-test captures continue while their
state still holds.

## Disk space

* The ring itself stops at the reserve (8 GB free), so the thresholds below
  are reached only when captures and other files use the reserve.
* Below `warn_free_mb` (2 GB) operators get a warning every 10 minutes.
* Below `critical_free_mb` (512 MB) the ring shrinks, oldest segment first,
  until that much is free again. Event captures are never deleted
  automatically; the warning says to download and delete old captures.

## API

| Route | |
| --- | --- |
| `GET /api/recordings` | every recording: `kind` = `rolling`, `capture`, `attachment` or `legacy` |
| `GET /api/recordings/store` | ring status, captures in progress, captures grouped by type, legacy files, settings |
| `POST /api/recordings/snapshot` | `{label, before_s, after_s}` manual capture (SendCommands) |
| `PUT/POST /api/recordings/settings` | administrators |
| `DELETE /api/recordings/{id}`, `POST /api/recordings/{id}/delete` | administrators; captures, attachments and legacy files only, with the checks of `POST /api/data/delete` (`?protected=1&accepted_fire=1`; see below) |
| `POST /api/data/delete/preview`, `POST /api/data/delete`, `GET /api/data/delete/audit` | administrators (`delete_saved_data`): preview, multi-item delete and audit of captures, recordings, simulator runs and fire archive records ([backend contract](../backend-contract.md#deleting-saved-data)) |
| `GET /api/recordings/{id}/file` | the SQLite file (not the segment being written) |
| `GET /api/recordings/{id}/manifest` | a capture's manifest |

Recording ids stay one URL segment, so CSV export, the report studio, replay
and SD import take any of them: `groundstation_recording_<stamp>.db` (legacy),
`rolling.segment_<stamp>.db` and `event.<type>.<folder>.db`. A board SD
import into a capture is saved in that capture's folder and listed as its
attachment (`event.<type>.<folder>.groundstation_recording_<token>.db`). The
date-range CSV and the "all recordings" report read the ring and the legacy
files (captures are copies of ring data).

## Deleting captures and recordings

Captures are never deleted automatically; an administrator deletes them from
the app (`POST /api/data/delete`, preview first:
[backend contract](../backend-contract.md#deleting-saved-data)). Deleting a
capture removes its whole folder: `recording.db`, `manifest.json`, the burn
report (`burn_report.json`, `burn_thrust.csv`), CSV exports, board SD launch
files (`board_sd/`), attachments (SD imports) and anything else stored there;
an imported replay bundle is such a capture (`imported`). The preview lists
each file with its size. The fire archive record made from a fire capture
stays (it holds its own copy of the thrust curve and traces) and is deleted
separately. Deleting an attachment removes only that file (and its CSV).
Deleting a legacy file removes it and the CSV beside it.

A fire capture (with a burn report or a fire archive record), a launch
capture and an operator's saved capture (Manual: "Save last 5 minutes",
snapshots) are protected: the delete needs `protected: true`. The capture of
the fire the motor fit uses also needs `accepted_fire: true`. Never deleted:
rolling segments (the ring budget), the recording being written, a capture
still being saved or written (partial or journal files, its burn report being
computed, a board SD lead-up download into it); the folder is held against a
burn report recompute from the check to the removal. Every delete request is
audited (user, device, item, size, result; refused requests too) in
`<data>/data_delete_audit.jsonl`, and a removal only after its `deleting`
line is written.

`/api/recording_status` and the `recording_status` WebSocket message carry
`always_on` and `captures` (in progress) for the status indicator shown in the
Actions tab.

## Board SD launch files

FC (`irec_LAUNCH-*.csv`), DAQ (`DAQ_LAUNCH_*.CSV`) and external-board
(`HTFP_LAUNCH_*.CSV`, [external board SD format](../integration/external-board-sd-format.md))
launch files follow the GS launch capture automatically, in every station mode (launch, HITL run or,
without a launch capture, the integrated ground test capture):

* **DAQ, over the network.** When a launch capture (not a HITL run) is saved, the station
  lists the DAQ's `/LAUNCH` folder as soon as SD downloads are allowed
  (Idle, Landed or Recovery, nothing running) and downloads every launch
  file it does not have, one at a time.
* **FC (and DAQ), by SD import.** The FC does not serve its card over the
  network; a launch file imported against any recording (Data Export › SD
  recovery) is matched as well. The SD import itself is unchanged.
* **Any board, by upload.** `POST /api/board_sd/uploads?filename=<name>`
  (Recordings › Board SD files, or an unattended client with a board data
  upload token, permission `upload_board_data`) takes one file with no
  recording id; the station matches it to its fire, waits for a capture still
  recording, or lists candidates when several or none fit (`matched`,
  `pending`, `ambiguous`, `no_capture`, `invalid`). Details, the HTFP file
  format and the token endpoints:
  [external board SD format](../integration/external-board-sd-format.md).
* **Matching.** A file's network-UTC rows (`time_source=network`) must
  overlap a capture window (±5 s); a launch or HITL capture wins over an
  overlapping ground-test or fill-and-dump-test capture (HTFP files of a
  fill and dump test attach to its capture this way; its DAQ part is cut from
  the DAQ session file, see [fill-dump-test.md](fill-dump-test.md)). Files with only local time cannot be
  dated and stay where they are. The order does not matter: files downloaded
  before the capture was saved are attached when it is.
* **Stored** unchanged in `<capture>/board_sd/<BOARD>/<file>`, listed in
  the manifest's `board_sd` (board, file, bytes, SHA-256, first/last UTC,
  rows, how it was matched and where it came from), downloadable from
  `GET /api/recordings/{id}/board_sd/{board}/{file}`. The same file offered
  twice is attached once.
* **Lead-up.** Boards switch to their launch file only when they learn of the
  launch: the DAQ at Launch acceptance (its launch file runs from the arrival
  of the `DAQ_LOG_CLOCK` deadline, published as Launch is accepted, about one
  10 s countdown before T0, to T+20 s), the FC at the accepted Launch command
  or detected boost. Neither can hold a minute of full-rate rows in RAM (the
  FC's 32/16 KiB SD buffers cover under a second; the DAQ uses 757 of
  768 KiB of RAM), so the minute before the launch file's first row is taken
  from the board's regular session file of the same boot and saved as
  `<file>.leadup.csv`. It ends exactly at the launch file's first row (rows
  strictly before it), so the two never overlap. 60 s covers arming, the
  countdown, igniter and pilot transients and the pre-liftoff baseline; the GS
  capture itself keeps 10 min of network telemetry.
* **DAQ lead-up fetch.** Attaching a DAQ launch file queues a background job
  (`sd-downloads/DAQ/leadup/jobs.json`) that reads only the needed part of the
  DAQ's session file over the SD stream, which reads any byte range: the last
  blocks of each regular file identify the session that ended at the launch,
  a binary search of single blocks finds the window start, and blocks are then
  read in order until a row reaches the launch file's first row. A session file
  of 16 MB or less is downloaded whole and kept instead. The job never competes
  with live work: it runs only in the SD download states (Idle, Landed or
  Recovery, no fill or launch sequence), pauses while any other SD transfer runs
  and for 10 s after any command transmission, is rate-limited
  (`GS_SD_LEADUP_MAX_BYTES_PER_SEC`, default 8 KiB/s, half the operator
  download rate), and keeps its offsets on disk so it resumes after a link drop
  or a station restart. Only the extracted window is kept for a large file.
  Progress shows in the Recordings panel (`board_sd_fetch` in
  `/api/recordings/store`). An ordinary file imported by hand supplies the
  lead-up the same way (FC lead-ups need the FC card).

## RRLS

An RRLS records its own ring and captures from what it receives. Recording
has no commands, so nothing is proxied to the primary.
