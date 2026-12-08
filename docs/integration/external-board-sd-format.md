# External board SD files: format, upload and merge

How a board that is not on SEDSnet (first the HTFP, the hybrid test-fire
package with its 1000 kg cell, 50 kg cell and one PT, the ox tank PT or the
combustion chamber PT by its pressure role) writes its fire files so
the Ground Station merges them with the fire, and how any board's SD files
(DAQ, FC, HTFP) reach the station without anyone naming a recording. The
same board's live stream during the fire, the 1000 kg load definition and the
launch clock are in [htfp-live-ingest.md](htfp-live-ingest.md).

Code: `backend/src/board_upload.rs` (upload, matching, waiting files, upload
tokens), `backend/src/recording_store/board_sd.rs` (attaching to a capture),
`backend/src/burn_report/merge.rs` (reading the rows),
`backend/src/tank_source.rs` (one tank PT per fire, the rule shared with the
live ingest), `backend/src/chamber_source.rs` (the pressure role and one
chamber PT per fire). Tests:
`backend/src/board_upload/tests.rs`, `backend/src/burn_report/tests.rs`.

## 1. What happens to a file

1. The file is uploaded (section 5): from the Recordings panel by an operator,
   or by the board's own client with an upload token.
2. The station reads its network-UTC rows and finds the fire capture they
   overlap (section 4). No recording id is needed.
3. The file is saved unchanged in `<capture>/board_sd/<BOARD>/<file>` and
   listed in the capture manifest's `board_sd`, exactly like a DAQ launch file
   downloaded over the network.
4. The burn report of that capture is recomputed at once from every merged
   source (station telemetry, DAQ SD, HTFP SD): thrust, impulse, burn time,
   tank and chamber pressure. With any board SD launch file it is **final**.
5. The merged replay (`merge-sd.<capture id>`) shows the file's rows: DAQ
   load cells, chamber PT and the Valve Board PT as the station's own types
   (sender `DAQ_SD`); any other board's rows as `<BOARD>_SD_<SENSOR>`
   (`HTFP_SD_KG1000_V`, `HTFP_SD_TANK_PRESSURE_V`, `HTFP_SD_LOAD_KG`).

**The Valve Board PT file.** The Valve Board has no SD card. It sends its PT
samples (SEDSnet datatype `VALVE_PRESSURE_SD_V1`, 4 ms capture period) to the
DAQ, which writes them into its own SD files as sensor `valve_pressure_psi`
(`# channel=valve_pressure_psi,source_node=VB,datatype=VALVE_PRESSURE_SD_V1,...`).
Uploading the DAQ's launch file (`DAQ_LAUNCH_*.CSV`) is therefore how the
Valve Board PT is reconciled with the fire on site: those rows fill every gap
of the radio telemetry of the same PT.

## 2. The external-board file format (version 1)

The SEDS SD long CSV the DAQ writes (DAQ-Board `Core/Inc/sd_record_format.h`,
`docs/sd-record-format.md`): one sample per row, one header line, then `#`
metadata lines, then data rows. UTF-8 (ASCII in practice), `LF` or `CRLF`
line ends, no byte-order mark needed (one is ignored), comma separated,
RFC 4180 quoting allowed (the station unquotes `"..."`).

### 2.1 File name

`<BOARD>_LAUNCH_<n>.CSV`, for the HTFP `HTFP_LAUNCH_0001.CSV`,
`HTFP_LAUNCH_0002.CSV`, ...: 1-96 characters of `A-Z a-z 0-9 _ - .`, not
starting with `.`, ending in `.csv` or `.CSV`. Use a new `<n>` for every
fire: a second file with the same name attached to the same capture replaces
the first one's entry. `_LAUNCH` marks a fire file; a name without it is an
ordinary file, which only supplies the minute before an attached launch file
of the same board (lead-up) and is never matched to a fire on its own.

Known external boards: `HTFP` (`board_sd::EXTERNAL_BOARDS`; another board is
one entry there).

### 2.2 Header lines

| Line | Required | Content |
| --- | --- | --- |
| 1 | **yes** | the column header, exactly: `timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence` |
| within the first 17 lines | **yes** | the format line: `# seds-sd,format=external,version=1,board=HTFP` followed by optional keys (below) |
| any `#` line | recommended | `# seds-sd-records,...`: one entry per sensor, `label:v=<unit of value>:a=code:r=<unit of raw_value>:c=<unit of calibrated_value>`. Informational. Never write `v=ovr` (that DAQ marker means the `value` column holds an over-range flag; in this format `value` is the reading) |
| any `#` line | recommended | `# calibration,<key>=<value>,...`: the coefficients the board converted with. The HTFP UI writes (`ui/UI/gs_sd_export.py`) `loadcell_input=adc_volts`, then per load cell (`kg1000`, `kg50`) `<cell>_slope` and `<cell>_intercept` (a linear calibration, kg per volt), `<cell>_fit=<fit type>` with that fit's coefficients `<cell>_a` .. `<cell>_e` and `<cell>_x0` (only those it has), and `<cell>_tare` (the zero reading); for its PT, named by the role (`tank_` for `ox_tank`, `chamber_` for `chamber`, none for `off`), `<pt>_slope_psi_per_code` and `<pt>_intercept_psi` (STM32 ADC codes to psig), `<pt>_fit`, its coefficients and `<pt>_tare`. A cell without a calibration has no keys (and no rows). Kept with the file; the station does not reconvert and does not need any key |
| any `#` line | recommended | `# channel=<sensor>,source_node=HTFP,adc=...,adc_channel=...,raw_units=V,converted_units=kg,sample_rate_hz=1000`: one per sensor |

Keys of the format line (`key=value`, comma separated, any order after
`# seds-sd,`):

| Key | Required | Meaning |
| --- | --- | --- |
| `format` | **yes** | `external` |
| `version` | **yes** | `1` |
| `board` | **yes** | the board name, the same as the file name's prefix (`HTFP`) |
| `firmware` | no | the writer's revision, informational |
| `tick_hz` | no | the rate of `uptime_ticks`, informational |
| `schema` | no | informational |
| `pressure_role` | no | what the board's one PT measures: `ox_tank` (rows `tank_pressure_v`), `chamber` (rows `chamber_pressure_v`) or `off` (no PT rows). Absent: `ox_tank`, or `off` with `tank_pressure_disabled=1`. Sections 6 and 6.1; the role table is in [htfp-live-ingest.md](htfp-live-ingest.md) |
| `kg50_absent` | no | `1` (or `true`): the board has no calibrated 50 kg cell, so the file has no `kg50_v` rows; not a fault (section 2.4) |
| `tank_pressure_disabled` | no | the older form of `pressure_role != ox_tank`: `1` (or `true`) when the board's PT is not the tank PT; the file has no `tank_pressure_v` rows and the station does not treat that as a fault (section 6). When both keys are present they must agree (`pressure_role=chamber` or `off` with `1`, `ox_tank` with `0`) |

The station rejects (`invalid`, section 5.3) a file whose line 1 differs,
whose format line is missing, has another `format`/`version`, or names a
board other than the file name's; whose `pressure_role` is unknown or
contradicts `tank_pressure_disabled`; that has rows of a PT its role does
not have (`tank_pressure_v` outside `ox_tank`, `chamber_pressure_v` outside
`chamber`; the reason names the line); or that has `kg50_v` rows while it
says `kg50_absent=1`. It keeps every other `#` line unchanged
with the file.

### 2.3 Data rows (columns)

| # | Column | Required | Content |
| --- | --- | --- | --- |
| 0 | `timestamp_ms` | **yes** | integer: network UTC, ms since 1970 (section 3) when `time_source=network`; otherwise the board's uptime ms |
| 1 | `monotonic_ms` | **yes** | the board's uptime, ms (integer or decimal), non-decreasing in one file |
| 2 | `sensor` | **yes** | the sensor label (section 2.4) |
| 3 | `value` | **yes** | the calibrated reading in the sensor's converted unit (kg, psig), decimal; `inf` / `-inf` when the ADC was over range (the station leaves those samples out of the curve and flags the gap); may be empty when `calibrated_value` holds it |
| 4 | `raw_adc_code` | no | the ADC code (integer) |
| 5 | `raw_value` | recommended | the raw reading in its raw unit: ADC-pin volts for every sensor here |
| 6 | `calibrated_value` | recommended | the same number as `value` |
| 7 | `time_source` | **yes** | `network` (the row is on network UTC and is used) or `local` (no UTC yet: kept in the file, never aligned or used) |
| 8 | `adc_temperature_c` | no | empty, or the ADC die temperature |
| 9 | `adc_temperature_code` | no | empty, or its code |
| 10 | `uptime_ticks` | no | the board's tick count at the sample |
| 11 | `uptime_frequency_hz` | no | the tick rate |
| 12 | `record_sequence` | recommended | an integer that increases by one per row of the file (gaps show lost rows) |

All 13 columns are present in every row (empty fields allowed where the table
says so). Rows of different sensors may interleave in any order; rows of one
sensor are in time order.

### 2.4 Sensor names and units

The DAQ's own labels (DAQ-Board `Core/Src/sd_card.c`, `<sensor>_<unit of raw_value>`),
so the station reads an HTFP file and a DAQ file the same way:

| Sensor | Required | `raw_value` | `value` / `calibrated_value` | Meaning |
| --- | --- | --- | --- | --- |
| `kg1000_v` | **yes** | ADC-pin volts | kg | the 1000 kg cell (HTFP: AD7193 ch1), calibrated with the board's KG1000 calibration, tared |
| `kg50_v` | when the board has a calibrated 50 kg cell (below) | ADC-pin volts | kg | the 50 kg cell (HTFP: AD7193 ch0), calibrated, tared |
| `tank_pressure_v` | only with `pressure_role=ox_tank` (section 6) | ADC-pin volts | psig | the ox tank PT (HTFP: STM32 ADC). The label is the station's tank-pressure name (`tank_pressure`, the Valve Board PT's `PRESSURE_TRANSDUCER_CALIBRATED`) with the DAQ's unit suffix; the DAQ's `valve_pressure_psi` stays the Valve Board's own |
| `chamber_pressure_v` | only with `pressure_role=chamber` (section 6.1) | ADC-pin volts | psig | the combustion chamber PT (HTFP: the same STM32 ADC input). The same label as the DAQ's chamber PT |
| `load_kg` | no | (empty) | kg | the derived load, section 2.5 |

**No calibrated 50 kg cell.** `kg50_v` is optional. A board without a
calibrated KG50 says `kg50_absent=1` on its format line and writes no
`kg50_v` rows (with `kg50_absent=1` they are refused). A file that has no
`kg50_v` rows without saying so (for example one whose `# seds-sd-records`
line lists `kg50_v` but whose cell was never calibrated, as the HTFP UI writes
it) is accepted and read the same way; the burn report's `kg50_absent` flag
notes which case it was. The burn report then computes the thrust from
`kg1000_v` alone (section 2.5) and leaves the fill reading and everything
derived from it out.

The load-cell units are the DAQ's: `raw_value` is volts at the ADC pin (the
DAQ's `loadcell_input=adc_volts`), `value` is the calibrated mass in kg the
board's own UI shows. The station uses `value` (else `calibrated_value`) and
never reconverts `raw_value`. Other sensors may be added with their own
labels; the burn report ignores them and the replay shows them.

### 2.5 The derived load column (`load_kg`)

The board's derived thrust load for the same instant, in kg, with the
definition of the live ingest (`docs/integration/htfp-live-ingest.md`
section 1, `thrust_load.rs`): KG1000 plus the KG50 unloading relative to the
KG50 reference before T0, which outside a fire window is exactly
`kg1000 + max(0, -kg50)` (the 50 kg cell is fully unloaded before the 1000 kg
cell sees anything, so a negative KG50 reading counts toward the load). Its
row has `value` and `calibrated_value` and empty raw fields; write it with the
`kg1000_v` sample it belongs to.

It is optional and informational: the station stores it with the file and
shows it in the replay (`HTFP_SD_LOAD_KG`), but the burn report never reads
it and never checks it. The report computes the thrust from `kg1000_v` and
`kg50_v` itself, relative to the pre-ignition KG50 level
(`burn_report/thrust.rs`: thrust = g·(F + (R_pre − R) − burned)), the same
computation as for DAQ data, so a board need not get the derivation right for
the impulse to be right. Without KG50 rows (`kg50_absent`) it is thrust =
g·F, F being KG1000 less its settled level after the burn (the same baseline
as with KG50); the report says `kg50_absent: true` and has no fill reading,
propellant consumed, Isp, O/F or model prediction (nothing is estimated in
their place).

### 2.6 Time base: network UTC

`timestamp_ms` of a `network` row is the time on the **station's** network
clock (the clock every SEDSnet board and the station's telemetry use), in ms.
The station aligns rows by that number alone: there is no per-file offset and
no fitting. Matching to a capture tolerates ±5 s; the merge into the burn
report and the replay uses the timestamps as they are, so their error is the
board's alignment error (keep it under 10 ms; the thrust curve is binned at
20 ms and the ignition reference is the Valve Board's main-valve open).

A board off SEDSnet (the HTFP) gets the station's clock through its client:

1. `GET /api/network_time` (Bearer, `view_data`) answers
   `{"timestamp_ms": <station network UTC>}`.
2. Note the client's monotonic clock just before the request (`t0`) and when the
   answer arrives (`t1`). `offset = timestamp_ms − (t0 + t1) / 2` against the
   client's own clock. Take the sample with the smallest `t1 − t0` of about 10,
   refresh every minute, and drop samples with a round trip over 200 ms.
3. Stamp every sample `client_clock + offset`, with `time_source=network`.
   Before the first good sample, write `time_source=local` (those rows are
   kept, never aligned).

The HTFP's launch file covers T0 − 15 s to T+20 s (the DAQ's window). The
station's launch capture spans the whole launch with 10 min before and 5 min
after (the default capture policy, Recordings › settings), so the file falls
well inside it.

### 2.7 Limits

| Limit | Value |
| --- | --- |
| File size | 256 MiB per upload (`GS_BOARD_UPLOAD_MAX_BYTES`, up to 4 GiB); a launch window at 1 kHz on three sensors plus `load_kg` is about 15 MB |
| Sample rate | up to 1 kHz per sensor (the burn report bins at 20 ms; faster adds nothing) |
| Rows per capture | the merged replay reads at most 4,000,000 board SD rows per capture over all its files |
| Files | one launch file per board per fire; at most 64 uploaded files waiting for a capture or an operator choice on the station (section 5.4) |
| Waiting time | a file waiting for an operator choice is dropped after 7 days |

### 2.8 Example

This exact file (`docs/integration/examples/HTFP_LAUNCH_0001.CSV`) is parsed,
uploaded and matched by the test
`board_upload::tests::the_documented_example_is_this_file_and_the_station_accepts_it`,
which also checks that this block is the file verbatim. T0 is
2027-01-15 08:00:00 UTC; at T+1 s the 50 kg cell reads −0.5 kg. Its
`load_kg` rows use the outside-fire form `kg1000 + max(0, -kg50)` (223.0 + 0.5);
a real HTFP writes the live definition (section 2.5) and the station accepts
either. A real HTFP export (analog_tears f272f7e,
`backend/src/board_upload/fixtures/HTFP_LAUNCH_0001_f272f7e.CSV`) is checked
by `a_real_htfp_export_is_accepted_merged_and_replayed_as_written`.
The same fire with the PT as the chamber PT, as the HTFP writes it
(`tank_pressure_disabled=1,pressure_role=chamber` and `chamber_pressure_v`
rows), is `docs/integration/examples/chamber/HTFP_LAUNCH_0001.CSV`, checked by
`the_documented_chamber_example_is_accepted_as_the_chamber_pt`.

```csv
timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence
# seds-sd,format=external,version=1,board=HTFP,firmware=htfp-1.0.0,tick_hz=1000
# seds-sd-records,kg1000_v:v=kg:a=code:r=V:c=kg,kg50_v:v=kg:a=code:r=V:c=kg,tank_pressure_v:v=psig:a=code:r=V:c=psig,load_kg:v=kg
# calibration,loadcell_input=adc_volts,kg1000_slope=400,kg1000_intercept=0,kg1000_fit=linear,kg1000_tare=0,kg50_slope=20,kg50_intercept=0,kg50_fit=linear,kg50_tare=0,tank_slope_psi_per_code=0.201465201,tank_intercept_psi=-125,tank_fit=linear
# channel=kg1000_v,source_node=HTFP,adc=AD7193,adc_channel=1,raw_units=V,converted_units=kg,sample_rate_hz=1000
# channel=kg50_v,source_node=HTFP,adc=AD7193,adc_channel=0,raw_units=V,converted_units=kg,sample_rate_hz=1000
# channel=tank_pressure_v,source_node=HTFP,adc=STM32_ADC,raw_units=V,converted_units=psig,sample_rate_hz=1000
# channel=load_kg,source_node=HTFP,derived=kg1000_plus_kg50_unloading,converted_units=kg
1799999999000,49000,kg1000_v,1.2,10066,0.003,1.2,network,,,49000,1000,0
1799999999000,49000,kg50_v,8.3,1392509,0.415,8.3,network,,,49000,1000,1
1799999999000,49000,tank_pressure_v,700.0,4095,3.3,700.0,network,,,49000,1000,2
1799999999000,49000,load_kg,1.2,,,1.2,network,,,49000,1000,3
1800000000000,50000,kg1000_v,1.2,10066,0.003,1.2,network,,,50000,1000,4
1800000000000,50000,kg50_v,8.3,1392509,0.415,8.3,network,,,50000,1000,5
1800000000000,50000,tank_pressure_v,700.0,4095,3.3,700.0,network,,,50000,1000,6
1800000000000,50000,load_kg,1.2,,,1.2,network,,,50000,1000,7
1800000000500,50500,kg1000_v,221.4,1857238,0.5535,221.4,network,,,50500,1000,8
1800000000500,50500,kg50_v,4.86,815373,0.243,4.86,network,,,50500,1000,9
1800000000500,50500,tank_pressure_v,650.0,3847,3.1,650.0,network,,,50500,1000,10
1800000000500,50500,load_kg,221.4,,,221.4,network,,,50500,1000,11
1800000001000,51000,kg1000_v,223.0,1870660,0.5575,223.0,network,,,51000,1000,12
1800000001000,51000,kg50_v,-0.5,-83886,-0.025,-0.5,network,,,51000,1000,13
1800000001000,51000,tank_pressure_v,600.0,3599,2.9,600.0,network,,,51000,1000,14
1800000001000,51000,load_kg,223.5,,,223.5,network,,,51000,1000,15
1800000001001,51001,kg1000_v,223.04,1870995,0.5576,223.04,network,,,51001,1000,16
1800000001001,51001,kg50_v,-0.5,-83886,-0.025,-0.5,network,,,51001,1000,17
1800000001001,51001,tank_pressure_v,600.0,3599,2.9,600.0,network,,,51001,1000,18
1800000001001,51001,load_kg,223.54,,,223.54,network,,,51001,1000,19
```

## 3. Other boards through the same path

| Board | File | Rows the station uses |
| --- | --- | --- |
| DAQ | `DAQ_LAUNCH_*.CSV` (its `/LAUNCH` folder) and ordinary `DAQ_*.CSV` (lead-up only) | `kg1000_v`, `kg50_v` (and the older `kg1000_network`, `kg50_network`), `chamber_pressure_v`, `valve_pressure_psi` (the Valve Board PT) |
| FC | `irec_LAUNCH-*.csv` and ordinary `irec-*.csv` (lead-up only) | everything, in the merged replay; the burn report uses none |
| HTFP | `HTFP_LAUNCH_*.CSV` | `kg1000_v`, `kg50_v`, and by its `pressure_role` `tank_pressure_v` or `chamber_pressure_v` |

DAQ and FC files are taken in their own formats (no `format=external` line
needed). Every board's file needs network-UTC rows.

## 4. Matching a file to its fire

The file's network-UTC span is its first to last `time_source=network`
`timestamp_ms`. Capture windows are widened by 5 s on each side for the
board's clock slack. The same rules apply to an operator's upload and to an
unattended client's:

1. A launch, HITL or ground-test capture **still recording** overlaps the
   span: the file **waits** for it (`pending`) and is attached when that
   capture is saved, automatically (section 5.4).
2. Otherwise the saved **launch and HITL** captures the span overlaps
   (ground-test captures only when no launch or HITL capture does). Exactly
   one: **matched**.
3. Several: the one whose window holds the whole span, if exactly one does,
   is matched; otherwise the file is **ambiguous** and waits for the operator
   to choose among the candidates listed.
4. None: **no capture**. The file waits with the nearest captures listed
   (launch, HITL, ground test and manual, nearest first) for the operator to
   choose; an operator may save a manual capture covering the time first.

The launch (or HITL) capture exists for every launch, also one with no
Flight Computer: a HITL run or a fire with no FC, where no FLIGHT_STATE
Launch opens it, gets it from the station's countdown (`trigger:
launch_clock` in the manifest `details`), opened when the T- clock starts
with the same 10 min pre-roll. It ends at the T-clock reset (Reset all
boards), an abort, or 5 min after T0 when nothing resets the clock (a HITL
clock with no Valve Board stays T- past T0), then its post-roll
([rolling recording](../backend/rolling-recording.md#launches-with-no-flight-state)).
A file uploaded during it is `pending` and is matched once it is saved.

An operator's choice (`capture=` on the upload, or the attach endpoint) can
name any saved capture; it is recorded as `matched_by: operator`. Automatic
matches are `matched_by: utc_window`.

## 5. Uploading

### 5.1 Permission and tokens

This is the one description of the permission and the tokens for every
board-data endpoint: the SD upload here and the HTFP live ingest
([htfp-live-ingest.md](htfp-live-ingest.md) section 2).

The permission is **`upload_board_data`** ("Upload and stream board data").
Administrators hold it; an administrator can grant it to an account in
Admin › Users (or `POST /api/admin/users/create` with
`"permissions": {"upload_board_data": true}`). It grants no view or command
access and anonymous access never holds it: a holder can upload and stream
board data and read back its uploads' and its stream's status, nothing else.

An unattended client uses a **board data upload token**: a Bearer token
`gsu1.<random>`. A device gets one by **pairing** ([device-pairing.md](device-pairing.md)):
an administrator shows a one-time code under Settings › Ground Station ›
Pairing › Pair extra hardware, the device's operator enters it on the device
(HTFP UI: Pair with station) and the device claims its token with
`POST /api/pairing/claim` (no sign-in; label `"<kind>: <device name>"`, valid
365 d by default, re-pairing the device revokes its earlier token). An
administrator can also issue one by hand in the UI under Data Export tab ›
Recordings › Upload board SD files › Board data upload tokens (administrators)
(or `POST /api/admin/upload-tokens`). Both are the same token: it holds only
`upload_board_data` and reaches only:

* `/api/board_sd/uploads` and `/api/board_sd/uploads/*` (this page);
* `POST /api/ingest/live/HTFP` and `GET /api/ingest/live/HTFP` (live ingest
  and its status);
* `GET` and `POST /api/ingest/live/HTFP/calibration` (the station-owned HTFP
  calibration and the HTFP's upload of its own, [htfp-live-ingest.md](htfp-live-ingest.md) section 2.6);
* `POST /api/auth/logout`.

Every other endpoint answers 403, and a token in a `?token=` query is
refused. A token stays valid while it is unexpired (1 h to 365 d, default
30 d), not revoked, and its issuer is still an enabled administrator. Only its
SHA-256 is stored; the token is shown once.

| Endpoint | Who | Body / answer |
| --- | --- | --- |
| `POST /api/admin/upload-tokens` | administrator | `{"label": "HTFP UI", "ttl_hours": 720}` → `{"id","token","label","issuer","created_ms","expires_at_ms","permissions":["upload_board_data"]}` |
| `GET /api/admin/upload-tokens` | administrator | the same without `token`, every unexpired token, with `"paired": {"kind","device_name","device_id"}` for a token pairing issued (null otherwise) |
| `POST /api/admin/upload-tokens/{id}/revoke` | administrator | `{"revoked": 1}` |

The HTFP UI needs nothing else while it streams: every live-ingest reply
carries `server_utc_ms` (its clock sync), the launch clock and T0.
`GET /api/launch_clock` and `GET /api/network_time` need `view_data`; a client
that wants them without streaming uses an account holding both permissions.

### 5.2 `POST /api/board_sd/uploads`

```
POST /api/board_sd/uploads?filename=HTFP_LAUNCH_0001.CSV[&capture=event.launch.<folder>.db]
Authorization: Bearer gsu1.…
Content-Type: text/csv
<the file's bytes, unchanged>
```

* `filename` (required): the file's name (section 2.1).
* `capture` (optional): the operator's choice, a saved capture's recording id.
* Body: the raw file, not multipart. `Content-Type` must be `text/csv`,
  `text/plain`, `application/csv` or `application/octet-stream` (parameters
  such as `; charset=utf-8` allowed), else 415.
* Idempotent: the upload id is the file's SHA-256. The same bytes again change
  nothing and answer the current state with `"already": true` (the existing
  match, or the waiting status, re-evaluated).

```sh
curl -sS -X POST \
  -H "Authorization: Bearer $GS_UPLOAD_TOKEN" \
  -H "Content-Type: text/csv" \
  --data-binary @HTFP_LAUNCH_0001.CSV \
  "http://<station>/api/board_sd/uploads?filename=HTFP_LAUNCH_0001.CSV"
```

### 5.3 Answers

Every answer to a file (2xx and 422) is one JSON object:

```json
{
  "status": "matched",
  "upload_id": "<sha-256 of the file>",
  "file": "HTFP_LAUNCH_0001.CSV",
  "board": "HTFP",
  "bytes": 2875,
  "data_from_ms": 1799999999000,
  "data_to_ms": 1800000001001,
  "rows": 20,
  "already": false,
  "capture": {
    "id": "event.launch.2027-01-15_08-00-00_launch.db",
    "event_type": "launch",
    "label": "Launch",
    "window_start_ms": 1799999940000,
    "window_end_ms": 1800000090000,
    "overlap_ms": 2001,
    "covers_file": true,
    "open": false,
    "burn_report_id": "launch.2027-01-15_08-00-00_launch"
  },
  "matched_by": "utc_window",
  "candidates": [],
  "message": "HTFP_LAUNCH_0001.CSV attached to \"Launch\"; its burn report is being recomputed with it"
}
```

| `status` | HTTP | Meaning | Client action |
| --- | --- | --- | --- |
| `matched` | 200 | attached to `capture` (`already`: it was before) | done |
| `lead_up` | 200 | an ordinary file: supplied the minute before an attached launch file | done |
| `pending` | 202 | the fire capture is still recording (`capture.open`, no `id` yet); kept and attached when it is saved | done (poll `GET …/{upload_id}` to see the match) |
| `ambiguous` | 202 | several fires fit; kept; `candidates` lists them | done; an operator chooses |
| `no_capture` | 202 | no fire fits; kept; `candidates` lists the nearest captures | done; an operator chooses (an ordinary file is not kept) |
| `invalid` | 422 | the file cannot go through this path; `message` says why (name, header, format line, board, no network-UTC rows) | fix the writer; do not retry the same bytes |

Other answers are plain text: 400 (no `filename`, empty or interrupted body),
401/403 (token), 413 (over the size limit, also from `Content-Length`), 415
(content type), 429 (64 files already waiting), 507 (the station's disk reserve
reached). Retry 5xx later with the same bytes; it stays idempotent.

### 5.4 While the capture is still being written

The HTFP closes its file at T+20 s and uploads it at once; the station's launch
capture is still recording then (it runs until the launch ends plus its
post-roll, 5 min by default, and is copied out of the ring a few seconds
later; with no flight state the launch ends at the T-clock reset or 5 min
after T0, section 4). The upload answers `pending`
(202) and the file waits in `recordings/board_sd_uploads/`. When the capture is
saved, the station places every waiting `pending` file by the rules of section
4 (also re-checked every 15 s and after a restart), so it is matched,
ambiguous or no_capture exactly as if it had been uploaded after the capture
closed. A retry of the same bytes while it waits answers `pending` with
`already: true`. Nothing is merged into a capture before it is saved.

### 5.5 Waiting files

| Endpoint | Answer |
| --- | --- |
| `GET /api/board_sd/uploads` | `{"uploads": [waiting files], "max_bytes", "max_waiting", "boards"}`; a waiting file has `upload_id`, `file`, `board`, `bytes`, `data_from_ms`, `data_to_ms`, `rows`, `uploaded_ms`, `uploaded_by`, `status` (`pending`, `ambiguous`, `no_capture`), `message`, `candidates` |
| `GET /api/board_sd/uploads/{upload_id}` | the upload's current answer (section 5.3): waiting, or `matched` with its capture; 404 when unknown |
| `POST /api/board_sd/uploads/{upload_id}/attach` | `{"capture": "<recording id>"}`: the operator's choice; answers like an upload (404 for an unknown capture) |
| `DELETE /api/board_sd/uploads/{upload_id}` | drops a waiting file (204) |

## 6. Tank pressure: one source per fire

**The rule** (`backend/src/tank_source.rs`; the same text is in
[htfp-live-ingest.md](htfp-live-ingest.md) section 3 and
[external-board-sd-format.md](external-board-sd-format.md) section 6). A fire
uses exactly **one** ox tank PT: the **Valve Board PT** when it is present and
healthy, else the **HTFP PT** when it is a candidate. They are never summed or
averaged; the other one stays recorded and shown as the secondary trace.

Health of a PT, first match wins (field values in `valve_board` / `htfp`):

| Health | When |
| --- | --- |
| `absent` | no reading for more than 1 s |
| `disabled_at_source` | the HTFP's `pressure_role` is not `ox_tank` (`chamber` or `off`, or the older `tank_pressure_disabled`): the HTFP is **not a candidate**, and this is never a fault |
| `sensor_fault` | Valve Board only: an `F` (invalid), `S` (stale) or `I` (implausible) tank PT report (`gse/overpressure.rs`) from 60 s before the fire window to its end; live, also while the station does not trust the Valve Board PT as `invalid`, `implausible` or `valve_board_untrusted` |
| `railed` | half or more of the readings of the last second at or beyond -25 / 1990 psi (the 0-2000 psi PT's ends) or invalid / over range (needs a whole second, at least 5 readings) |
| `floating` | half or more of the readings of the last second under **40 psi**, judged only **in the fire window before T0**, where the tank is full; live, also while the station does not trust the Valve Board PT as `floating` |
| `flat` | bit-identical readings of at least 40 psi for 3 s (at least 10 readings) lasting past T0 |
| `healthy` | none of these |

**Noise.** The Valve Board tank PT has up to **±20 psi** of noise, connected
or floating. A floating input reads about 0 ± 20 psi, and so does a connected
PT on a vented tank, so floating is never judged at rest and its threshold is
twice the noise (40 psi) while the tank must be pressurized. A connected PT's
noise never repeats one value for 3 s, so only a stuck sensor reads flat; a
drained tank reading about 0 after the burn is not flat.

The fire window is T0 - 15 s to T0 + 20 s (the DAQ launch file's). The
decision, the same everywhere:

1. the Valve Board PT when it is `healthy`;
2. else the HTFP PT when it is usable (not `absent`, not
   `disabled_at_source`), `reason` naming the Valve Board's problem;
3. else the Valve Board PT anyway when it has readings, with
   `tank_pt_suspect: true` (and the burn report's `tank_pt_suspect` warning
   flag);
4. else `none`.

Both sides report it as `tank_pressure_source` with the same fields:
`source` (`valve_board`, `htfp`, `none`), `reason`, `valve_board`, `htfp`
(the health values above), `secondary` (the other source, or null) and
`tank_pt_suspect`. The two adapters differ only in when they judge:

* **Live** (`htfp_live/tank_source.rs`, T0 = the launch clock's): the source
  is picked when the fire window opens and switched **once**, from the Valve
  Board PT to the HTFP PT, if the Valve Board PT fails during the window
  while the HTFP is usable; never back. Outside a fire window the same rule
  is shown unlatched over the last 60 s (without floating and flat, which
  need a T0).
* **After the fire** (`tank_source::select`, called by the burn report on the
  merged telemetry and SD files, T0 = the burn report's ignition reference):
  the readings from 1.5 s before ignition to 1 s after the burn (at least
  3 s), absent also meaning a gap over 1 s anywhere in that span.

**Station trust.** The live adapter also reads the station's Valve Board PT
trust (`gse/overpressure.rs`, safety catalog `overpressure-trust`; served as
`ox_tank_pt_trusted` / `ox_tank_pt_untrusted_reason` in `/api/gse/status`),
one lock-free load per evaluation. While the station does not trust the
Valve Board PT because it is `floating` (repeated implausible steps, or the
Valve Board's `I` report), the Valve Board PT's health is `floating`; for
`invalid`, `implausible` or `valve_board_untrusted` (the Valve Board's own
`[U]`) it is `sensor_fault`. The fire then uses the HTFP PT when one is
usable, and the `reason` names the trust (`[station Valve Board PT trust:
…]`). `untrusted_startup` (just after a start, about 0 psi) and `stale`
(which `absent` covers) leave the health to the readings, so a fire start
never flips on them. After the fire, the burn report counts the Valve
Board's recorded `[U]` reports with its `F`/`S`/`I` ones.

**Safety.** The choice is display and record only. HTFP pressure never feeds
overpressure protection, Abort, automatic abort, fill or any other automatic
action. Nothing automatic acts on an untrusted Valve Board PT either: while
the station or the Valve Board does not trust it (floating included), their
overpressure protection only closes the supplies and warns, never relieves
or aborts (safety catalog `overpressure-trust`). That is the overpressure
monitor's own rule; it does not read the tank-source choice, and choosing
the tank source changes nothing the overpressure protection or Abort uses.

After-the-fire specifics (live: [htfp-live-ingest.md](htfp-live-ingest.md)
section 3):

* The Valve Board PT is its live telemetry plus the `valve_pressure_psi`
  rows of the DAQ file; the HTFP PT is the `tank_pressure_v` rows of its
  file. Fault reports are the station's recorded `F`/`S`/`I` alerts and the Valve
  Board's `[U]` (untrusted reading) reports.
* An HTFP file whose PT is not the tank PT (`pressure_role=chamber` or `off`,
  or `tank_pressure_disabled=1`) has no `tank_pressure_v` rows, and the HTFP
  PT is `disabled_at_source`, not `absent`, never a fault. The live ingest
  uses the same names (`"pressure_role"`, `"tank_pressure_disabled": true`)
  and the same rule.
* The burn report carries `tank_pressure_source` (the fields above);
  `tank_curve`, `tank_psi_at_ignition`, `tank_psi_end`, `tank_psi_max`, the
  prediction and the N2O temperature come from the chosen source only;
  `tank_secondary_curve` holds the other source's 0.1 s medians for display;
  the flags are `tank_pt_htfp` (info) when the HTFP PT is used and
  `tank_pt_suspect` (warn) when a Valve Board PT that is not healthy is used.
* The capture shows the choice too: its manifest's
  `details.tank_pressure_source` holds the same object.

## 6.1 Chamber pressure: one source per fire

**The rule** (`backend/src/chamber_source.rs`; the same text is in
[htfp-live-ingest.md](htfp-live-ingest.md) section 3.1). A fire uses exactly
**one** combustion chamber PT: the **DAQ chamber PT** when it is installed and
healthy, else the **HTFP PT** in its `chamber` role, else the DAQ chamber PT
anyway, marked suspect. They are never summed or averaged; the other one
stays recorded and shown as the secondary trace. The health values (`daq` /
`htfp`: `healthy`, `absent`, `not_installed`, `disabled_at_source`,
`over_range`, `no_signal`, `invalid`), the decision table and the live
adapter are in [htfp-live-ingest.md](htfp-live-ingest.md) section 3.1.

After the fire (`chamber_source::select`, called by the burn report, T0 =
the ignition reference), judged from 1.5 s before ignition to 1 s after the
burn (at least 3 s):

* The DAQ chamber PT is the DAQ file's `chamber_pressure_v` rows merged with
  the station's `COMBUSTION_CHAMBER_PRESSURE` telemetry (DAQ SD preferred);
  the HTFP chamber PT is the `chamber_pressure_v` rows of an HTFP file with
  `pressure_role=chamber`. The HTFP's rows are never merged into the DAQ's
  (HTFP rows an earlier station version TEMPORARILY fed into that telemetry,
  marked `payload_json` `{"fed_from":"HTFP"}`, are left out; in a
  merged replay without a DAQ chamber reading the file's
  `chamber_pressure_v` rows also show as `COMBUSTION_CHAMBER_PRESSURE` from
  `HTFP_SD`: [htfp-live-ingest.md](htfp-live-ingest.md) section 3.2).
* A PT is `absent` without readings across the span (or with a gap over 1 s
  in it), `over_range` with an over-range (`inf` / `-inf`) reading in it, and
  `no_signal` when its burn peak is no more than 5 psi over its pre-ignition
  level (the burn report's `chamber_pt_invalid`). An HTFP file in another
  role makes the HTFP PT `disabled_at_source`, never a fault.
* The burn report carries `chamber_pressure_source` (`source` `daq`, `htfp`
  or `none`, `reason`, `daq`, `htfp`, `secondary`, `chamber_pt_suspect`);
  `chamber`, `chamber_curve`, the `chamber_pt_invalid` and
  `chamber_over_range` flags and the burn phases come from the chosen source
  only; `chamber_secondary_curve` holds the other source's 0.1 s medians for
  display; the flags are `chamber_pt_htfp` (info) when the HTFP PT is used
  and `chamber_pt_suspect` (info) when a DAQ chamber PT that is not healthy
  is used. The capture's manifest has it as `details.chamber_pressure_source`.
* Display and record only: the HTFP chamber value never feeds Abort,
  automatic abort, the DAQ's dead chamber PT check, sequencing or any other
  automatic action.
