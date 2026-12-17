# HTFP live ingest, the 1000 kg load and the launch clock

The HTFP (hybrid test-fire package) is an external STM32 board with its own
PyQt UI: a 1000 kg cell, a 50 kg cell and one PT, streamed over a SiK
radio to the HTFP UI. The PT's **pressure role** says what it measures: the
ox tank (`ox_tank`), the combustion chamber (`chamber`) or nothing (`off`).
This page is the station-side contract for:

1. the one definition of the 1000 kg load including the KG50 unloading;
2. streaming HTFP samples into the station live (`POST /api/ingest/live/HTFP`);
3. the tank pressure source the station uses per fire (Valve Board or HTFP),
   and (3.1) the chamber pressure source (DAQ or HTFP), with (3.2) the
   TEMPORARY stand-in of the HTFP chamber PT in the DAQ chamber channel;
4. how the HTFP UI follows the station's launch clock to open and close its
   launch file.

SD-card files and their automatic upload after the fire are in
[external-board-sd-format.md](external-board-sd-format.md); both use the
board name `HTFP`, the permission `upload_board_data` and its upload tokens
(described there, section 5.1), the pressure role (`pressure_role`, with the
older flag `tank_pressure_disabled`), the load definition of section 1 here
and the one tank-source and chamber-source rules (sections 3 and 3.1 here,
sections 6 and 6.1 there).

**The pressure role**, the same live and on the SD card:

| `pressure_role` | Pressure field (live / SD sensor) | Tank source rule | Chamber source rule |
| --- | --- | --- | --- |
| `ox_tank` | `tank_psi` / `tank_pressure_v` | the HTFP PT is a candidate (section 3) | HTFP `disabled_at_source` |
| `chamber` | `chamber_psi` / `chamber_pressure_v` | HTFP `disabled_at_source`, never a fault | the HTFP PT is a candidate (section 3.1) |
| `off` | none | HTFP `disabled_at_source`, never a fault | HTFP `disabled_at_source` |

Absent, the role is `ox_tank`, unless `tank_pressure_disabled` is true, which
then means `off` (so senders that predate the role keep working). When both
are sent, `tank_pressure_disabled` must equal `pressure_role != ox_tank`; a
contradiction is refused (live: `400 pressure_role`; SD: `invalid`). A
pressure field that does not match the role is refused the same way.

**Safety.** HTFP values are display and record only. They never feed
overpressure protection, Abort, automatic abort, fill, fill cutoff or trim,
the Launch mass gate, the DAQ's dead chamber PT check (`chamber_no_signal`),
sequencing or any other automatic decision; the HTFP chamber value included
(test `htfp_live::tests::htfp_chamber_pressure_never_reaches_any_automatic_action`). The ingest handler
runs in its own HTTP task, takes only its own short locks, never waits on the
station's database (accepted samples go to a bounded recorder queue; a full
one is a `503` to the client) and keeps half of the database queue free for
the station's own telemetry, so it cannot delay
the safety task or a manual Abort. The tank source selector reads the Valve
Board PT from the live display broadcast and notes Valve Board PT fault
reports with a lock-free store; it changes nothing the protection uses. The
chamber source selector likewise reads the DAQ's own chamber rows from the
broadcast and notes the DAQ's `chamber_no_signal` fault with a lock-free
store after the DAQ input-health alerting; nothing reads its choice but the
HTFP status, the ingest replies and the operator messages.

Code: `backend/src/thrust_load.rs` (load definition),
`backend/src/htfp_live.rs` (ingest, status), `backend/src/tank_source.rs` (the
tank-source rule) and `backend/src/htfp_live/tank_source.rs` (its live
adapter, per fire), `backend/src/chamber_source.rs` (the pressure role and
the chamber-source rule) and `backend/src/htfp_live/chamber_source.rs` (its
live adapter). Fixtures: `backend/tests/contract-fixtures/integration/htfp-live-*.json`.

## 1. One definition: the 1000 kg load with the KG50 unloading

**How the stand is loaded.** The rocket hangs from the 50 kg fill cell
(KG50). KG50 is tared immediately before fill with the empty rocket hanging
and the lines connected (docs/loadcell-investigation-2026-11.md), so during
fill and at ignition it reads the loaded propellant (the fill mass: KG50 is the
default `FillSource`; usual fill 8-8.5 kg). Thrust first unloads KG50: from
its pre-ignition value down through its tare (propellant weight carried) and
on to its zero-load plateau, which is below the tare by the empty rocket's
hanging weight (2026-11-16: pre-ignition +5.65 kg, plateau -38.23 kg). Only
then does the rocket press the 1000 kg cell (KG1000).

A **negative KG50 reading** therefore means the rocket weighs less on KG50
than it did empty at tare: thrust is carrying the whole propellant load plus
that much of the dry rocket. `max(0, -KG50)` alone misses the propellant part
of the unloading (the 5-8.5 kg between the pre-ignition reading and the tare),
so inside a fire the reference is the pre-ignition KG50.

**The definition (HTFP copies this exactly):**

```text
load_kg(t) = KG1000(t) + max(0, KG50_ref - KG50(t))

KG50_ref = median of KG50 over [T0 - 3.0 s, T0 - 0.2 s]   while T0 - 0.2 s <= t <= T0 + 20 s
           (fewer than 5 samples there: the newest KG50 sample before T0 - 0.2 s; none: 0)
         = 0, the tared KG50 zero                         otherwise (no launch clock, before
                                                           T0 - 0.2 s, after T0 + 20 s)

KG1000, KG50: calibrated kg of the same instant. KG50(t) is the newest KG50
sample at or before t, at most 250 ms older; without one the load is invalid
(not KG1000 alone).
T0: the station launch clock's T0 (section 4).
```

* **No GS launch clock** (a stand-alone HTFP fire): T0 is the HTFP's own
  pilot-valve opening from its firing sequence. This matches the station,
  whose T0 becomes the first observed pilot opening when that is earlier than
  the countdown end. Whenever the GS clock is not `idle`, use the GS T0.
* **No calibrated 50 kg cell** on the HTFP: `load_kg = KG1000` and the live
  batches say `"kg50_absent": true` (section 2). The "no KG50 sample within
  250 ms makes the load invalid" rule applies only to a calibrated cell that
  went stale.

Outside a fire window this is exactly `KG1000 + max(0, -KG50)`. The raw cells
stay visible and recorded unchanged; the fill mass, fill cutoff and trim and the
Launch mass gate keep using the KG50 mass as before.

Where it is used:

| Place | Data |
| --- | --- |
| Live, DAQ cells | derived row `LOADCELL_THRUST_LOAD_KG` (sender `DAQ`), next to every `LOADCELL_WEIGHT_KG`; recorded like it. Data › Loadcell › 1000kg shows it as "Load (1000 kg + 50 kg unloading)". |
| Live, HTFP | the HTFP computes `load_kg` with this definition and sends it (section 2); recorded in `HTFP_LIVE[2]`. |
| Motor export | `load_with_kg50_unloading.csv` in the motor bundle (Flight review), from the merged cells (DAQ SD preferred), T0 = the burn report's ignition reference. |
| Burn report | `thrust = g * (KG1000 + (R_pre - KG50) - burned)`, `R_pre` over the same window. |

**Live and the burn report differ, deliberately, in three ways:**

1. The burn report subtracts the burned propellant (`burned(t) = (R_pre -
   R_post) * impulse fraction(t)`), which needs the settled post-burn KG50. Live
   data cannot know it, so after the burn the live load keeps the burned
   propellant mass (`R_pre - R_post`, about 12 kg on 2026-11-16) as an offset
   until T0 + 20 s, and then the tare offset (`max(0, -KG50)`).
2. The burn report does not clamp the KG50 difference at zero (an impact
   spike on drop-back is flagged instead); live clamps it so that KG50 noise
   above its reference before ignition never adds phantom load.
3. The burn report's T0 is its ignition reference (main valve open), found
   from the data; live uses the launch clock's T0 (the countdown end, or the
   first observed T+ anchor if earlier). Both use the same reference window
   (`thrust_load::REFERENCE_WINDOW_MS`, the burn report's `pre_window`).

**DAQ SD.** The DAQ sends raw volts live, so the station computes the load;
the DAQ firmware needs no change. The DAQ SD launch file carries calibrated
`kg1000_kg`/`kg50_kg` rows (DAQ-side calibration) besides the volts; the
motor export applies this definition to the merged SD and network cells. A
DAQ SD file resolved into a recording gets `LOADCELL_WEIGHT_KG` and
`LOADCELL_50_WEIGHT_KG` rows only, not `LOADCELL_THRUST_LOAD_KG`.

## 2. Live ingest: `POST /api/ingest/live/HTFP`

### Why HTTP POST batches

The station records through a bounded recorder queue; a batch either fits or
is refused, which maps directly onto HTTP status codes and `Retry-After`. Each batch is independent and idempotent (samples at or
before the last accepted `utc_ms` are dropped), so a client resends after any
failure without session state, reconnect logic or application-level acks. It
uses the existing Bearer authorization per request, and 5-10 requests per
second on a kept-alive connection is cheap. A WebSocket would need its own
ack/flow-control protocol for the same guarantees. The launch clock comes back
in every reply (section 4), so the HTFP needs no second connection while
streaming.

### Auth and permission

`Authorization: Bearer <token>` with the permission **`upload_board_data`**.
The permission, the board data upload tokens (`gsu1.…`) and accounts are
described once, for both this endpoint and the SD upload, in
[external-board-sd-format.md](external-board-sd-format.md) section 5.1. In
short: the HTFP UI **pairs** with the station and receives its upload token
by itself ([device-pairing.md](device-pairing.md): an administrator shows a
code under Settings › Ground Station › Pairing › Pair extra hardware, the HTFP
operator enters it in the HTFP UI's Pair with station, which calls
`POST /api/pairing/claim`). An administrator can still issue a token by hand
(Data Export tab › Recordings › Upload board SD files › Board data upload
tokens (administrators), or `POST /api/admin/upload-tokens`). Either token
reaches
`POST /api/ingest/live/HTFP`, `GET /api/ingest/live/HTFP`,
`GET`/`POST /api/ingest/live/HTFP/calibration` (section 2.6) and the SD upload
endpoints, nothing else. Every reply carries `server_utc_ms` and the launch
clock, so the token alone is enough to stream.

`GET /api/ingest/live/HTFP` (stream status) and
`GET /api/ingest/live/HTFP/calibration` take `view_data` or
`upload_board_data`.

**Use plain HTTP for the HTFP client:** `http://<station>:3000`. The
station's HTTPS certificate is self-signed; a client that wants HTTPS must
load the station's certificate (`$GS_TLS_DIR/cert.pem` on the station) as its
CA, or pin the `tls_cert_sha256` its pairing answer carries
([device-pairing.md](device-pairing.md)), or the TLS handshake fails. The token is a bearer secret either way: keep
the HTFP on the station's own network.

### Request

`Content-Type: application/json`, at most 256 KiB, at most 1000 samples.
Send every 100-200 ms (100-200 samples at 1 kHz). An empty `samples` array is
a valid heartbeat (it returns the launch clock and the tank and chamber
sources).

JSON Schema:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "gs26.htfp-live.v1",
  "type": "object",
  "additionalProperties": false,
  "required": ["schema", "source", "stream_id", "samples"],
  "properties": {
    "schema": {"const": "gs26.htfp-live.v1"},
    "source": {"const": "HTFP"},
    "stream_id": {"type": "string", "pattern": "^[A-Za-z0-9._:-]{1,64}$",
                  "description": "New value per HTFP UI start; a new stream restarts duplicate tracking"},
    "seq": {"type": ["integer", "null"], "minimum": 0, "description": "Echoed back; optional"},
    "pressure_role": {"enum": ["ox_tank", "chamber", "off"],
                  "description": "What the HTFP PT measures. Absent: ox_tank, or off when tank_pressure_disabled is true"},
    "tank_pressure_disabled": {"type": "boolean",
                  "description": "Older form of pressure_role != ox_tank (HTFP not a tank PT candidate, missing tank_psi no fault); when both are sent they must agree"},
    "kg50_absent": {"type": "boolean", "default": false,
                  "description": "The HTFP has no calibrated 50 kg cell: kg50 is omitted and load_kg is kg1000; no fault"},
    "kg1000_absent": {"type": "boolean", "default": false,
                  "description": "The HTFP has no usable 1000 kg cell (not fitted, uncalibrated or faulted): kg1000 and load_kg are omitted, the PT still streams; no fault. Only to a station whose replies list it in features"},
    "pressure_absent": {"type": "boolean", "default": false,
                  "description": "The HTFP PT is in fault: tank_psi / chamber_psi omitted, their absence no fault. Only to a station whose replies list it in features"},
    "calibration_revision": {"type": "integer", "minimum": 0,
                  "description": "The station HTFP calibration revision (section 2.6) the calibrated values of this batch were computed with; absent: the HTFP's own local calibration. Only to a station whose replies list htfp_calibration in features; batches split where it changes"},
    "samples": {
      "type": "array", "maxItems": 1000,
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["utc_ms"],
        "properties": {
          "utc_ms": {"type": "integer", "description": "GS network UTC ms of the sample, strictly increasing"},
          "kg1000": {"type": ["number", "null"], "minimum": -200, "maximum": 1500,
                     "description": "Required unless kg1000_absent (counted in kg1000_missing otherwise)"},
          "kg50": {"type": ["number", "null"], "minimum": -100, "maximum": 150,
                   "description": "Required unless kg50_absent; omit or null when kg50_absent"},
          "load_kg": {"type": ["number", "null"], "minimum": -200, "maximum": 1700,
                      "description": "kg1000 with the KG50 unloading, section 1; null without a valid kg1000 (or, unless kg50_absent, kg50)"},
          "tank_psi": {"type": ["number", "null"], "minimum": -50, "maximum": 2500,
                       "description": "Only with pressure_role ox_tank; omit or null otherwise"},
          "chamber_psi": {"type": ["number", "null"], "minimum": -50, "maximum": 2500,
                          "description": "Only with pressure_role chamber; omit or null otherwise"},
          "kg1000_v": {"type": ["number", "null"], "minimum": -0.05, "maximum": 0.05,
                       "description": "KG1000 AD7193 pin volts, sent even when the cell is absent, uncalibrated or faulted (kg1000_absent describes kg1000 only). Only to a station whose replies list raw_volts in features"},
          "kg50_v": {"type": ["number", "null"], "minimum": -0.05, "maximum": 0.05,
                     "description": "KG50 AD7193 pin volts, as kg1000_v"},
          "pt_v": {"type": ["number", "null"], "minimum": -1, "maximum": 6,
                   "description": "PT connector volts, in every pressure_role including off (pressure_absent describes tank_psi / chamber_psi only)"}
        }
      }
    }
  }
}
```

Example (`integration/htfp-live-request.json`):

```json
{
  "schema": "gs26.htfp-live.v1",
  "source": "HTFP",
  "stream_id": "htfp-boot-3f2a",
  "seq": 4711,
  "pressure_role": "ox_tank",
  "tank_pressure_disabled": false,
  "samples": [
    {"utc_ms": 1767225600000, "kg1000": 0.42, "kg50": 7.95, "load_kg": 0.42, "tank_psi": 612.4},
    {"utc_ms": 1767225600001, "kg1000": 0.43, "kg50": 7.95, "load_kg": 0.43, "tank_psi": 612.4}
  ]
}
```

The PT as the chamber PT (`integration/htfp-live-request-chamber.json`):

```json
{
  "schema": "gs26.htfp-live.v1",
  "source": "HTFP",
  "stream_id": "htfp-boot-3f2b",
  "seq": 12,
  "pressure_role": "chamber",
  "tank_pressure_disabled": true,
  "samples": [
    {"utc_ms": 1767225600000, "kg1000": 0.42, "kg50": 7.95, "load_kg": 0.42, "chamber_psi": 14.2},
    {"utc_ms": 1767225600001, "kg1000": 0.43, "kg50": 7.95, "load_kg": 0.43, "chamber_psi": 14.2}
  ]
}
```

`"tank_pressure_disabled": true` agrees with `chamber` and may be sent or left
out. The HTFP sends it, and leaves `pressure_role` out for `ox_tank` and
`off`, so those batches read the same to a station without `pressure_role`.
The PT off (`integration/htfp-live-request-off.json`, reply
`integration/htfp-live-reply-off.json`): no `pressure_role`,
`"tank_pressure_disabled": true` and no pressure field in the samples.

Timestamps are GS network time: sync the HTFP clock from
`GET /api/network_time` (`timestamp_ms`) or from `server_utc_ms` in each reply.

### Validation

* Structure (`schema`, `source`, `stream_id`, unknown fields, JSON numbers,
  an unknown `pressure_role`): the whole batch is refused with `400`. More
  than 1000 samples: `413`.
* Pressure role: `pressure_role` and `tank_pressure_disabled` that contradict
  each other, or any sample with a `tank_psi` value outside the `ox_tank`
  role or a `chamber_psi` value outside the `chamber` role (null counts as
  omitted): the whole batch is refused with `400 pressure_role` and a
  message naming the field and the role
  (`integration/htfp-live-reply-role-contradiction.json`).
* Per sample: `utc_ms` at or before the stream's last accepted sample (a
  resend, or out of order inside the batch) is dropped and counted in
  `duplicates`.
* Per field (one bad value never drops the rest of the sample or the batch;
  `features` lists `per_field_validation`): a value outside its range above,
  or not finite, is recorded as null and counted in `kg1000_out_of_range`,
  `kg50_out_of_range`, `load_out_of_range` or `psi_out_of_range`;
  `out_of_range` counts the samples that had at least one such field. A
  saturated 1000 kg cell (e.g. 4075 kg) so still lets the PT through.
* `load_kg` is recorded only with a valid `kg1000` and, unless `kg50_absent`,
  a valid `kg50` (otherwise null: its unloading term is undefined).
* `kg1000` missing while `kg1000_absent` is false: counted in
  `kg1000_missing`, the sample is kept with `kg1000` and `load_kg` null. With
  `kg1000_absent: true` it is no fault and a value sent anyway is ignored.
* `kg50` missing while `kg50_absent` is false: counted in `kg50_missing`, the
  sample is kept with `kg50` and `load_kg` null. With `kg50_absent: true` a
  missing `kg50` is no fault, a value sent anyway is ignored, and the station
  records `kg50` as null.
* Raw volts (`kg1000_v`, `kg50_v`, `pt_v`; `features` lists `raw_volts`)
  are checked like the calibrated fields: a value outside its range or not
  finite is recorded as null and counted in `kg1000_v_out_of_range`,
  `kg50_v_out_of_range` or `pt_v_out_of_range` (and `out_of_range`), the
  rest of the sample is kept. They are independent of `kg1000_absent`,
  `kg50_absent`, `pressure_absent` and `pressure_role`. A sample with only
  `utc_ms` and raw volts is valid (for example from an HTFP whose cells are
  all uncalibrated: `kg1000_absent`, `kg50_absent` and `pressure_absent` all
  true; `integration/htfp-live-request-raw.json`). A client that sends no
  raw fields (an older HTFP) is unaffected.
* A sample left with no valid value at all (calibrated or raw) is dropped and
  counted in `no_values`.
* `tank_psi` missing in the `ox_tank` role, or `chamber_psi` missing in the
  `chamber` role: the sample is accepted and counted in `tank_psi_missing` /
  `chamber_psi_missing` (fault indicators, also in `flags`). In the other
  roles, and with `pressure_absent: true` (the HTFP PT in fault), the
  field's absence is no fault and a value sent anyway is ignored.
* Clock skew, `clock_skew_ms = GS network now - newest utc_ms` (positive: late):
  - -250 ms to +5 s: accepted;
  - -2 s to -250 ms, or +5 s to +5 min: accepted, `flags` has `clock_skew`
    (late samples are recorded at their `utc_ms`: a resend after an outage);
  - beyond: the batch is refused with `409 clock_skew`; resync the clock (a
    batch more than 5 min late belongs in the SD upload). The late limit is
    in every reply as `limits.max_late_ms` (300000); a station without it
    takes 30 s.

### Responses

| Status | `status` / `code` | Meaning, client action |
| --- | --- | --- |
| `200` | `ok` | Accepted (see counts and `flags`). Continue. |
| `400` | `error` / `invalid_json`, `schema`, `source`, `stream_id`, `pressure_role` | Fix the client; do not resend. |
| `401` | (text) | No or expired token: log in again or use a valid token. |
| `403` | (text) | Token lacks `upload_board_data`. |
| `409` | `error` / `clock_skew` | Resync from `server_utc_ms`, then send new samples. |
| `409` | `error` / `not_primary` | This is an RRLS relay; stream to the primary station. |
| `409` | `error` / `stream_conflict` | Another HTFP client (another `stream_id`) sent a batch in the last 2 s: only one streams at a time. Stop the other client; this one takes over once the other has been silent for 2 s (`retry_after_ms` 2000). Nothing of the batch is recorded; `last_accepted_utc_ms` is null. Fixture `integration/htfp-live-reply-stream-conflict.json`. |
| `413` | `error` / `batch_too_large`, or a body over 256 KiB | Send smaller batches. |
| `429` | `error` / `rate_limited` | Over the rate limit: wait `retry_after_ms`, resend the same batch. |
| `503` | `error` / `busy` | The recorder queue is full (the station's disk is behind): nothing of the batch was taken (recorded). Its samples are still shown live, so the live view never waits for the recorder; the resend records them without showing them twice. Wait `retry_after_ms` (also `Retry-After` in seconds), resend everything after `last_accepted_utc_ms`. (Stations before the recorder queue could also answer `partial` / `busy`.) |

Reply body (`200`, `409`, `429`, `503`; fixtures `htfp-live-reply-*.json`):

```json
{
  "status": "ok",
  "seq": 4711,
  "accepted": 5, "duplicates": 0, "out_of_range": 0, "tank_psi_missing": 1, "chamber_psi_missing": 0,
  "kg50_missing": 0, "kg1000_missing": 0, "no_values": 0,
  "kg1000_out_of_range": 0, "kg50_out_of_range": 0, "load_out_of_range": 0, "psi_out_of_range": 0,
  "kg1000_v_out_of_range": 0, "kg50_v_out_of_range": 0, "pt_v_out_of_range": 0,
  "last_accepted_utc_ms": 1767225600004,
  "server_utc_ms": 1767225600090,
  "clock_skew_ms": 86,
  "flags": ["tank_psi_missing"],
  "retry_after_ms": null,
  "max_samples_per_batch": 1000,
  "features": ["kg1000_absent", "pressure_absent", "per_field_validation", "raw_volts", "htfp_calibration", "htfp_calibration_upload", "simulated_flag"],
  "limits": {"batches_per_s": 20, "samples_per_s": 2500, "max_late_ms": 300000},
  "launch_clock": {"kind": "t_minus", "anchor_timestamp_ms": 1767225590000, "duration_ms": 10000},
  "t0_utc_ms": 1767225600000,
  "tank_pressure_source": {
    "source": "valve_board", "reason": "Valve Board PT present and healthy",
    "valve_board": "healthy", "htfp": "healthy", "secondary": "htfp",
    "tank_pt_suspect": false,
    "fire_t0_utc_ms": 1767225600000, "fire_final": false,
    "valve_board_present": true, "htfp_present": true
  },
  "chamber_pressure_source": {
    "source": "daq", "reason": "DAQ chamber PT installed and healthy",
    "daq": "healthy", "htfp": "disabled_at_source", "secondary": null,
    "chamber_pt_suspect": false,
    "fire_t0_utc_ms": 1767225600000, "fire_final": false,
    "daq_present": true, "htfp_present": false
  },
  "htfp_calibration_revision": 3,
  "simulated": false
}
```

`features` says what this station accepts beyond v1; send a field only to a
station that lists it: `kg1000_absent`, `pressure_absent`,
`per_field_validation`, `raw_volts` (the per-sample `kg1000_v`, `kg50_v`,
`pt_v`), `htfp_calibration` (section 2.6: the batch field
`calibration_revision`, and `htfp_calibration_revision` in every reply),
`htfp_calibration_upload` (section 2.6: `POST
/api/ingest/live/HTFP/calibration`) and `simulated_flag` (the batch field
`simulated`, section 2.7).

Errors add `code` and `message`; the `400`/`413` structural errors are only
`{"status": "error", "code", "message"}`.

### Rate limits and backpressure

* At most 20 batches and 2500 samples per second (one-second window), 1000
  samples and 256 KiB per batch. Over the limit: `429`, `retry_after_ms` 500.
  Replies advertise the limits as `limits` (`batches_per_s`, `samples_per_s`,
  `max_late_ms`).
* A `200` means the batch is in the station's recorder queue (65,536 rows,
  about a minute of a full-rate stream with raw volts), not yet on disk; a
  background task hands it to the database queue in order while that queue
  keeps at least half its capacity free for the station's own telemetry.
  The handler never waits on the database (nor on the session database: an
  upload authorization is re-checked in the background, so a revoked token
  is refused within about 10 s). A full recorder queue is `503 busy` with
  `Retry-After`, and nothing of that batch is taken.
* Resending after an outage: resend in time order everything after
  `last_accepted_utc_ms` (the last reply's), up to `limits.max_late_ms` old.
  Everything at or before `last_accepted_utc_ms` is dropped as a duplicate,
  so resending is always safe; a sample before it that the station never got
  is not filled in (send in order). Late samples are recorded at their
  `utc_ms` and shown live as they arrive; the batch is flagged `clock_skew`
  when its newest sample is more than 5 s late. Keep unacknowledged samples
  for `max_late_ms` (or until the buffer's bound) and drop the oldest when it
  overflows; the SD upload after the fire is the complete record. Catching up
  stays inside the rate limit: 2500 samples/s drains a 100 s backlog of a
  290 samples/s stream in about 13 s.

### The HTFP client (analog_tears `ui/UI/gs_link.py`)

* Its token comes from pairing: Pair with station sends the station address
  and the code an administrator shows to `POST /api/pairing/claim`
  ([device-pairing.md](device-pairing.md)) with a stable `device_id`, and
  keeps the returned `token` (and `tls_cert_sha256` for HTTPS). A `401` later
  (revoked, expired, issuer no longer an administrator) means pair again.
* `POST /api/ingest/live/HTFP` every 150 ms with a board data upload token;
  an empty batch is a heartbeat; `launch_clock` and `t0_utc_ms` come from the
  replies.
* Network time: the offset from the reply with the shortest round trip of
  the last 10 `server_utc_ms` replies (none over 200 ms). Samples are sent
  only once the clock is valid. The HTFP UI streams a block as soon as the
  board reports its time synced and the block's board-mapped time agrees
  with the UI's network time on arrival (-250 ms to +1 s late); while they
  disagree (the board still holds syncs from before the station clock) the
  batches are heartbeats. The UI shows this as its Time sync indicator.
* Pacing: at most 300 samples per 150 ms batch (2000 samples/s), under the
  2500 samples/s limit even while it drains a backlog.
* After `429` or `503`: it keeps its buffer and waits
  `retry_after_ms` before resending everything after `last_accepted_utc_ms`
  (duplicates are dropped). Its status line names which: rate limit or
  recorder busy.
* After `409 clock_skew`: it drops the samples of that batch and resyncs the
  clock from the reply. It keeps unsent samples for `limits.max_late_ms`
  (30 s when the reply has none) and resends them in time order after an
  outage. Its HTTP timeout is 5 s. Other refusals (`409 stream_conflict` included) show
  in its status line; it keeps its buffer and tries again on the next tick.
* `tank_pressure_disabled` follows the operator setting and is always sent;
  `pressure_role` is sent only for `chamber`; `kg50_absent` is set when the
  HTFP has no calibrated 50 kg cell (or it is faulted). `kg1000_absent` is
  set when the 1000 kg cell is uncalibrated or faulted, but only to a station
  whose replies list `kg1000_absent` in `features`; an older station gets no
  samples from such a channel (it requires `kg1000`).

### 2.7 Simulated data

A batch of simulated data (an HTFP soak or bench run, not a real test) says
so: `"simulated": true` at batch level (to a station whose replies list
`simulated_flag` in `features`; an older station refuses the field as
unknown). A `stream_id` starting with `SIM-` (for example
`SIM-soak-2026-12-08T05:00:00Z`) counts the same, with or without the field.
A batch with neither is real.

Simulated data is validated, rate limited, deduplicated, logged and counted
like real data, but it is never mistaken for a real test:

* Every row it records has sender `HTFP_SIM` (not `HTFP`) and `payload_json`
  `{"simulated":true}`: `HTFP_LIVE`, `HTFP_KG1000_V`, `HTFP_KG50_V`,
  `HTFP_PT_V` and `HTFP_LIVE_SOURCE`. Recordings, captures and the CSV and
  report exports so list it as `HTFP_SIM` channels.
* The live display rows have sender `HTFP_SIM` too: the layouts' Data ›
  Loadcell › **HTFP SIMULATED** subtab charts them (titles start with
  SIMULATED); the HTFP subtab and the DAQ cards' HTFP stand-ins (sender
  `HTFP`) never show them.
* It never feeds the fire tank pressure selection (`tank_pressure_source`,
  `TANK_PRESSURE_SELECTED_PSI`), the chamber source rule (so never the DAQ
  chamber card's HTFP stand-in, `chamber_stand_in`), the burn report or the
  Flight review's motor review (they read sender `HTFP` only; so no burn or
  fire window is found from it).
* Each reply has `simulated` (this batch), the stream status has
  `simulated` (the last batch's) and each `recent_batches` entry has
  `simulated`; the UI's HTFP status card shows SIMULATED.

Tests: `htfp_live::simulated_tests`.

### What the station does with the samples

* Calibrates the raw volts itself with the station HTFP calibration (section
  2.6), per value: with a usable station channel and the sample's raw volts,
  `kg1000` (`htfp_kg1000`), `kg50` (`htfp_kg50`) and the PT's psi
  (`htfp_pt`, recorded as `tank_psi` in the `ox_tank` role, `chamber_psi` in
  the `chamber` role, none while `off`) are the station's values; without a
  usable station channel (or without the volts) the HTFP's calibrated field
  stands. When either cell is the station's, `load_kg` is recomputed with
  the section 1 definition (the same KG50 unloading the HTFP uses; T0 the
  launch clock's, in network time; with no KG50 calibrated anywhere and
  `kg50_absent`, KG1000 alone). A station value outside the field's range
  is null. The `*_absent` flags describe the HTFP's own fields and do not
  stop the station's calibration of the volts.
* Records every accepted sample at full rate: one row per sample, data type
  `HTFP_LIVE`, sender `HTFP`, timestamp `utc_ms`, values
  `[kg1000, kg50 or null, load_kg, tank_psi or null, chamber_psi or null]`
  (recordings made before the pressure role have the first four), as
  calibrated above. A sample left with no calibrated value adds no
  `HTFP_LIVE` row.
* Records where the values came from as `HTFP_LIVE_SOURCE` (sender `HTFP`)
  at the stream's first sample and whenever it changes: `[kg1000, kg50,
  load_kg, psi]`, each the station HTFP calibration revision the value was
  computed with, `-1` for the HTFP's own value, or null for no value.
* Records each raw value as a single-value row, sender `HTFP`, timestamp
  `utc_ms`: `HTFP_KG1000_V`, `HTFP_KG50_V`, `HTFP_PT_V` (volts). History can
  so be recalibrated later; the station does not recompute the live
  calibrated values from them. Rolling
  recording and event captures (launch, abort, sequences) include them like
  any telemetry; the CSV and report exports list them as channels
  `HTFP_LIVE[0..4]`.
* Shows 20 ms means live (the DAQ load-cell rate; the last, partial bin of
  a batch goes out with that batch, never held for the next) in Data › Loadcell › HTFP
  (1000 kg, 50 kg, load, tank pressure, chamber pressure, and the selected
  fire tank pressure), under the HTFP stream status card (the status below,
  polled once a second; the layout's `live_ingest_status`). The raw volts
  are shown as 20 ms means too (`HTFP_KG1000_V`, `HTFP_KG50_V`,
  `HTFP_PT_V`): the live raw stream the calibration tab calibrates the HTFP
  channels from (section 2.6).
* The burn report (and the Flight review's motor review) reads `HTFP_LIVE`
  as data: its load cells as the lowest-priority source (after the DAQ SD
  file, the HTFP SD file and the DAQ's telemetry) and its PT as the HTFP tank
  or chamber trace, so a fire with no DAQ gets a provisional report from the
  live stream alone; the HTFP SD launch file replaces the live rows once it is
  merged (and makes the report final). Without a KG50 (`kg50_absent`) the
  report is from KG1000 alone. The report's `trace_sources` and `coverage`
  (`htfp_live`, `htfp_live_rows`) say which source each trace came from
  (docs/apogee-planner.md section 8).
* Nothing else: no calibration or decision reads `HTFP_LIVE`. (Temporarily,
  the chamber value also stands in for the DAQ chamber PT in
  `COMBUSTION_CHAMBER_PRESSURE` while the DAQ is silent: section 3.2.)

`GET /api/ingest/live/HTFP` (`view_data` or `upload_board_data`) returns the stream status:
`connected` (a batch in the last 2 s), `stream_id`, `simulated` (the last batch was simulated data, section 2.7), `last_batch_age_ms`,
`last_accepted_utc_ms`, `clock_skew_ms`, `pressure_role` (the last batch's,
`ox_tank` before any), `tank_pressure_disabled` (`pressure_role != ox_tank`),
`kg50_absent`, `kg1000_absent`, `pressure_absent`, `batches`, `refused`, `totals` (the counts above),
`tank_pressure_source`, `chamber_pressure_source`, `chamber_stand_in`
(TEMPORARY, section 3.2: the HTFP chamber PT is shown as the DAQ chamber
pressure now), `htfp_calibration_revision` (section 2.6),
`calibration_revision` (the last batch's, null: the HTFP's local
calibration) and `calibration_current` (`calibration_revision ==
htfp_calibration_revision`: the HTFP's own values follow the station's
current calibration), `value_sources` (the last recorded sample's
`HTFP_LIVE_SOURCE` values), and for diagnosing gaps from either side:

* `recorder_queue`: `queued` (rows accepted, not yet handed to the database
  queue), `capacity`, `high_water` (the most queued since the station
  started).
* `current_gap_ms`: how long the stream has sent nothing (any request,
  heartbeats and refusals included), once that is over 2 s; null otherwise.
* `last_gap`: the last such silence that ended: `stream_id`,
  `started_utc_ms` (the last request before it), `ended_utc_ms`, `gap_ms`,
  `backfilled_samples` (samples accepted later whose `utc_ms` lies inside
  it: what a resend filled in).
* `refused_by_code`: refused requests since the station started, per `code`
  (`busy`, `rate_limited`, `clock_skew`, `stream_conflict`, `not_primary`,
  the `400` codes, `unauthorized`, `forbidden`).
* `recent_batches`: the last 50 requests, oldest first, each
  `received_utc_ms`, `stream_id` (null for an unreadable body), `seq`, `simulated`,
  `samples` (0: a heartbeat), `accepted`, `duplicates`, `http_status`,
  `status`, `code` and `duration_ms` (the station's time to answer).

`GET /api/ingest/live/HTFP/status` returns the same. Fixture
`integration/htfp-live-status-calibrated.json`.

The station log has the same: every request at debug (at most one line a
second, with the count not logged) and a debug summary per minute (batches,
samples sent and accepted, refusals); each refusal at warn (at most one per
`code` per 5 s, with the count since); a warning when the stream has sent
nothing for 2 s and an info line when it resumes, with the gap and how many
samples from inside it the resuming batch backfilled.

### 2.6 Station-owned HTFP calibration

The station keeps the HTFP's calibration: kg = f(volts) for `htfp_kg1000`
and `htfp_kg50` (AD7193 pin volts) and psi = f(volts) for `htfp_pt` (PT
connector volts, whatever its `pressure_role`). It is calibrated in the
station's Calibration tab from the live raw volts above, or uploaded by the
HTFP after its own calibration routine; the station applies it to the raw
volts it receives ("What the station does" above) and serves the same fits
to the HTFP, so both sides compute the same numbers.

* `GET /api/ingest/live/HTFP/calibration` (upload token or `view_data`;
  fixture `integration/htfp-calibration.json`):

  ```json
  {"revision": 1,
   "channels": {"htfp_kg1000": {"linear": {"m": 24875.5, "b": -12.25}, "zero_raw": 0.0004925,
                                "points": [{"expected": 0.0, "raw": 0.0004925}, {"expected": 250.0, "raw": 0.0105426}],
                                "fit": {"type": "linear", "a": null, "b": null, "c": null, "d": null, "e": null, "x0": null}},
                "htfp_kg50": null, "htfp_pt": null}}
  ```

  A channel is the load-cell calibration's generic channel
  (`linear`, `zero_raw`, `points[{expected, raw}]`, `fit{type,a,b,c,d,e,x0}`)
  with `raw` in volts and `expected` in kg (`htfp_kg1000`, `htfp_kg50`) or
  psi (`htfp_pt`); value = base(raw) - base(zero_raw), where base is the
  `poly2`..`poly4` fit (x = raw - x0) when its `a` and `b` are set, else
  `linear.m * raw + linear.b`. No MCP reference, no thermal compensation. A
  channel is served only with a usable fit (`poly2`..`poly4` with `a` and
  `b`, or `linear.m`); otherwise it is `null` and the HTFP keeps its own
  local calibration for that channel.
* `htfp_calibration_revision` in every ingest reply and in the stream status
  is the current revision: fetch the calibration before the first use and
  whenever it changes. Batches computed with it carry
  `calibration_revision` (absent: local calibration).
* A re-zero in the Calibration tab (docs/backend/calibration-rezero.md)
  changes only that channel's `zero_raw` (in the channel's raw units:
  volts, for `htfp_pt` the PT connector volts; null means no zero), never
  its fit, so a channel's usability is unchanged; an undo puts the old zero
  back. Points may carry `zero_raw_ref` (the zero they were captured
  against; the calibration tab's refit uses it); the HTFP's value does not
  depend on it and may ignore it. Each is a new, higher `htfp_calibration_revision` (the counter only
  increases): refetching on a changed revision is all the HTFP does.
  The station refuses re-zeros during the countdown and the fire window
  (T0 - 3 s .. T0 + 20 s), so the calibration does not change mid-burn.
* `POST /api/ingest/live/HTFP/calibration` (upload token,
  `upload_board_data`; feature `htfp_calibration_upload`): the HTFP's own
  calibration result, only the channels it sends
  (`integration/htfp-calibration-upload-request.json`):

  ```json
  {"channels": {"htfp_kg50": {"linear": {"m": 2010.5, "b": 0.0}, "zero_raw": -0.0001023,
                              "points": [{"expected": 0.0, "raw": -0.0001023}, {"expected": 20.0, "raw": 0.0098451}],
                              "fit": {"type": "linear"}}},
   "base_revision": 1}
  ```

  `base_revision` is the station revision the HTFP last fetched (null:
  none). The station adopts the channels into its store as the next revision
  and answers `200 {"revision": 2}`; each channel records its source
  (`htfp`, the time and `base_revision`), which the Calibration tab shows.
  Conflicts: last writer wins (an upload based on an older revision still
  replaces the channels it sends; the source shows it). A malformed body, an
  unknown field or channel, a channel that is not a calibration channel or
  has a non-finite value, or no channels: `400 {"status": "error", "code":
  "invalid_calibration", "message"}` with the reason
  (`integration/htfp-calibration-upload-reply-invalid.json`).
* The store is the station's own (`backend/data/htfp_calibration.json`;
  `backend/calibration/htfp_calibration_testing.json` in testing, as the
  load-cell calibration picks its files; `GS_HTFP_CALIBRATION_PATH`
  overrides). Saving it never moves the load-cell calibration revision or
  its mass-binding signature and publishes nothing to the DAQ.
  Before each save, re-zero, undo or upload the previous file is copied to
  `calibration_backups/htfp_calibration-r<revision>-<ms>.json` beside it, with
  all points. To go back: stop the station, copy the wanted backup over
  `htfp_calibration.json`, set its `revision` above the last one used (the
  HTFP refetches on a changed revision) and start the station.
* A point may carry `direction` (`up` or `down`: how the load was moving) and
  `at_ms` (when it was captured). Several points may have the same `expected`.
  Neither field enters a fit. The highest calibrated load is the largest
  `expected`.
* The Calibration tab edits it through `GET`/`POST /api/calibration/htfp`
  (the shape of `GET`/`POST /api/calibration`: `{version, revision,
  extra_channels, channel_sources}`, and a one-channel save `{channel,
  calibration, revision}`,
  same permission as every calibration save: calibration edit access).
  A save without `revision` is `428`, one from an older revision `409`.
  `/api/calibration_config` lists the three channels (each with
  `store: {"id": "htfp", "endpoint": "/api/calibration/htfp"}`) only while
  an HTFP is paired with this station (an unexpired upload token from
  [device-pairing.md](device-pairing.md); `requires_paired: "HTFP"`), and
  labels `htfp_pt` for the PT's current `pressure_role` (HTFP Tank PT,
  HTFP Chamber PT, HTFP PT (off)). The stored calibration is kept while no
  HTFP is paired.

## 3. Tank pressure source per fire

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

Live specifics (the SD files and the burn report:
[external-board-sd-format.md](external-board-sd-format.md) section 6):

* The Valve Board PT is `OX_TANK_PRESSURE` from `VB` as it arrives; the HTFP
  PT is `tank_psi` of the recorded samples, present while a batch with tank
  pressure arrived in the last second. The secondary trace stays recorded
  (`OX_TANK_PRESSURE`/`VB` or `HTFP_LIVE[3]`).
* The choice and its reason go out as an operator notification and are
  recorded as a message when the fire's source is picked, when it switches,
  and when the window closes ("Fire tank pressure recorded from …"). The
  selected trace is recorded at 20 ms as `TANK_PRESSURE_SELECTED_PSI`
  (sender `GS`, values `[psi, source]`, source 1 = Valve Board, 2 = HTFP).
* Every ingest reply and the status carry `tank_pressure_source`: the fields
  above plus `fire_t0_utc_ms` (the fire it belongs to, null outside a
  window), `fire_final` (the window closed; this is the fire's record),
  `valve_board_present` and `htfp_present`.

Whether the HTFP tank PT is a candidate is the **operator's setting in the
HTFP UI** (its pressure role, remembered; anything but `ox_tank` sends
`pressure_role` `chamber` or `off`, and `tank_pressure_disabled: true`). The
station does not drive it: it chooses per fire, and the HTFP PT is the
fallback when the Valve Board PT is faulted, which may only show during the
burn.

### 3.1 Chamber pressure source per fire

**The rule** (`backend/src/chamber_source.rs`; the same text is in
[external-board-sd-format.md](external-board-sd-format.md) section 6.1). A
fire uses exactly **one** combustion chamber PT: the **DAQ chamber PT** when
it is installed and healthy, else the **HTFP PT** in its `chamber` role. They
are never summed or averaged; the other one stays recorded and shown as the
secondary trace.

Health of a chamber PT, first match wins (field values in `daq` / `htfp`):

| Health | When |
| --- | --- |
| `not_installed` | DAQ, live: the station's chamber PT setting says none is connected (`COMBUSTION_CHAMBER_PT_INSTALLED` 0) |
| `disabled_at_source` | HTFP: its `pressure_role` is not `chamber`; never a fault |
| `absent` | no reading for more than 1 s (after the fire: in the judged span, or a gap over 1 s in it) |
| `over_range` | an over-range reading (ADC beyond full scale, the ±inf marker): live, in the last 60 s or since 60 s before the fire window; after the fire, in the judged span |
| `no_signal` | DAQ, live: the DAQ's `chamber_no_signal` input fault (DAQ_INPUT_HEALTH, raised by the DAQ only in the burn); after the fire, either PT: no pressure rise (burn peak no more than 5 psi over the pre-ignition level, the burn report's `chamber_pt_invalid`) |
| `invalid` | DAQ, live: `COMBUSTION_CHAMBER_RANGE_STATUS` outside the PT's nominal range (0-1000 psig, 0-5 V) for a whole second |
| `healthy` | none of these |

The decision, the same everywhere:

1. the DAQ chamber PT when it is `healthy`;
2. else the HTFP chamber PT when it is usable (not `absent`, not
   `disabled_at_source`), `reason` naming the DAQ PT's problem;
3. else the DAQ chamber PT anyway when it is usable (not `absent`, not
   `not_installed`), with `chamber_pt_suspect: true` (and the burn report's
   `chamber_pt_suspect` info flag);
4. else `none`.

It is reported as `chamber_pressure_source`, the same shape as
`tank_pressure_source`: `source` (`daq`, `htfp`, `none`), `reason`, `daq`,
`htfp` (the health values above), `secondary` (the other source, or null)
and `chamber_pt_suspect`. Live it adds `fire_t0_utc_ms`, `fire_final`,
`daq_present` and `htfp_present`, exactly like the tank's.

* **Live** (`htfp_live/chamber_source.rs`, T0 = the launch clock's): the DAQ
  PT is `COMBUSTION_CHAMBER_PRESSURE` (with `COMBUSTION_CHAMBER_RANGE_STATUS`
  and `COMBUSTION_CHAMBER_PT_INSTALLED`) from `DAQ` as it arrives; the HTFP
  PT is present while a batch with `chamber_psi` was recorded in the last
  second. Picked when the fire window opens and switched **once**, from the
  DAQ PT to the HTFP PT (for example when the DAQ raises `chamber_no_signal`
  at T+1.5 s); never back. The pick, a switch and the window's close go out
  as operator notifications ("Fire chamber pressure source: …"). Outside a
  fire window the same rule is shown unlatched over the last 60 s. There is
  no selected chamber trace; the HTFP chamber value is `HTFP_LIVE[4]` (and,
  temporarily, the DAQ chamber channel's stand-in: section 3.2).
* **After the fire** (`chamber_source::select`, called by the burn report,
  T0 = the ignition reference): the DAQ PT is the merged DAQ SD
  `chamber_pressure_v` rows and the station's `COMBUSTION_CHAMBER_PRESSURE`
  telemetry; the HTFP PT is its file's `chamber_pressure_v` rows (role
  `chamber`). Judged from 1.5 s before ignition to 1 s after the burn (at
  least 3 s).

**Safety.** The choice and the HTFP chamber value are display and record
only. They never feed Abort, automatic abort, the DAQ's dead chamber PT
check, sequencing, the safety task or any other automatic action; the DAQ's
own chamber alerts (`chamber_no_signal`, the CRITICAL over range in the burn)
come from the DAQ's own readings as before.

### 3.2 The HTFP chamber PT on the DAQ chamber card (layout stand-ins)

Live, nothing is written into the DAQ chamber channel any more. The
station layout's `stand_ins` (`backend/src/layout.rs` `StandIn`) tell the
UI which channels another board also measures: while the DAQ's
`COMBUSTION_CHAMBER_PRESSURE` (and its `LOADCELL_WEIGHT_KG` /
`LOADCELL_50_WEIGHT_KG`) has had no finite value for 2 s, the UI shows the
HTFP's from `HTFP_LIVE` (index 4, 0 and 1) on every view of that channel
(cards, diagrams, watch items), labelled with the real sender, `HTFP`.
Display only: recordings and exports keep each board's own rows. The
stream status's `chamber_stand_in` is still true while the chamber source
rule (section 3.1) would show the HTFP for the DAQ.

Recordings made before this change hold HTFP chamber rows fed into the DAQ
channel (`payload_json` `{"fed_from":"HTFP"}`); the module
`backend/src/htfp_chamber_feed.rs` keeps leaving them out of the burn
report, flight review and the chamber source rule, and still feeds a
replay's HTFP SD chamber rows:

* **Board SD.** In a merged (`merge-sd.*`) or SD-only replay, the
  `chamber_pressure_v` rows of an HTFP launch file (role `chamber`) also
  replay as `COMBUSTION_CHAMBER_PRESSURE` from `HTFP_SD` (beside the HTFP's
  own `HTFP_SD_CHAMBER_PRESSURE_V`), unless the replay holds a DAQ chamber
  reading (DAQ telemetry or a DAQ SD file; fed rows aside).

**Safety (older recordings and SD replays).** Fed rows are display and record only. They never pass through
the telemetry task, so no protection, Abort, automatic abort, dead chamber PT
check (`chamber_no_signal` is the DAQ's own input-health report), over-range
alert, fill or Launch gate, sequence or alert condition can see them. They
never make the DAQ chamber PT look present or healthy: the chamber source
rule's DAQ side skips them on the broadcast, and the burn report leaves them
out (the live cache by `is_injected`, recordings by the payload marker), so
its DAQ chamber PT stays the DAQ's. Tests:
`htfp_chamber_feed::tests` (the decision, and every reader of the channel
with why the fed rows are safe there),
`htfp_live::tests::the_htfp_chamber_pt_feeds_the_daq_chamber_channel_only_without_the_daq`,
`htfp_live::tests::fed_rows_never_make_the_daq_chamber_pt_look_present`,
`recording_replay::replay_modes_tests::htfp_sd_chamber_rows_stand_in_for_the_daq_chamber_pt_only_without_it`.

The Flight review's motor review and the UI's offline review of an exported
recording (a port of the burn report) leave the fed rows out too
(`flight_review::motor::fed_from_htfp`: the payload marker, or sender
`HTFP_SD`); the bundle's review inputs keep the marker on fed rows for that
(`flight_review/offline.rs`). They read the HTFP chamber PT from `HTFP_LIVE`
as the HTFP trace instead, labelled `htfp_live`.

## 4. Launch clock: opening and closing the HTFP launch file

`GET /api/launch_clock` (Bearer, `view_data`) returns
`{"kind", "anchor_timestamp_ms", "duration_ms"}` (`backend/src/state.rs`
`launch_clock_for_transition`, `state/launch_clock.rs`,
`telemetry_task/procedure_clock.rs`). There are no `t_minus`/`t_plus`
duration fields; `kind` is `"idle"`, `"t_minus"` or `"t_plus"`:

| `kind` | `anchor_timestamp_ms` | `duration_ms` | T0 |
| --- | --- | --- | --- |
| `idle` | null | the countdown length the next Launch runs, 10000 | none |
| `t_minus` | station UTC ms when the countdown started (Launch accepted) | the countdown length, 10000 | `anchor + duration` |
| `t_plus` | T0 in station UTC ms | null | `anchor` |

So `duration_ms` is **not** "ms to T0" in a live station: it is the whole
countdown length and stays 10000; the time to T0 is
`anchor + duration - now`. The ingest reply's `t0_utc_ms` gives T0
directly, and is the one to use.

**Time bases.** The launch clock (`anchor_timestamp_ms`, `GET
/api/launch_clock`, the WebSocket) runs on the station's procedure clock,
its host time. `utc_ms`, `server_utc_ms` and `GET /api/network_time` are GS
network time (the time the station synced to over SEDSnet; host time while it
has none). The two can differ by the host's clock error. The ingest reply
converts for you: `t0_utc_ms` and the `fire_t0_utc_ms` of its tank and
chamber sources (and the status's) are in network time, the base of
`server_utc_ms` and of your samples (`htfp_live.rs` `to_network`: T0 plus
network now minus procedure-clock now; unchanged while the station has no
network time). This is display only: the launch clock itself is never
changed. A client that reads `anchor_timestamp_ms` itself should take it as
host time. Only in the simulator's model clock (`procedure_clock` with a
virtual clock) is the reply anchorless: `anchor_timestamp_ms` null and
`duration_ms` the remaining (`t_minus`) or elapsed (`t_plus`) ms at the moment
of the reply. Handle both: with an anchor use it; without, use
`receipt + duration` (`t_minus`) or `receipt - duration` (`t_plus`).

Semantics to rely on:

* `t_minus` is never restarted by a repeated Launch; `t_plus` is final for the
  launch. On `t_minus` → `t_plus` the T+ anchor is `min(countdown end,
  observed pilot opening)`, so T0 can move **earlier** once; recompute the
  close time from the latest T0.
* A station clock reset (after an abort) returns the clock to `idle`, also
  from `t_minus`: keep the file to the close of the window you already opened
  (T0 + 20 s of the last T0 you saw), as the DAQ does.
* Opening at `max(T0 - 15 s, now)` and closing at T0 + 20 s is the DAQ's
  window (docs/backend/daq-launch-logging.md): the DAQ opens when the clock
  arrives (Launch acceptance, about 10 s before T0, never more than 15 s) and
  closes at T0 + 20 s. Keep a 15 s rolling pre-roll buffer so a file opened at
  T-10 s still covers T-15 s.

* The station's launch capture, which the uploaded launch file attaches to,
  opens with the countdown too when no flight state does (no Flight Computer,
  or HITL): a fire with only the HTFP still gets one, from 10 min before the
  countdown to the T-clock reset (or T0 + 5 min) plus its post-roll
  ([external board SD format](external-board-sd-format.md#4-matching-a-file-to-its-fire)).

**Better signals than polling:**

* While streaming live: every `POST /api/ingest/live/HTFP` reply (5-10 per
  second) carries `launch_clock` and `t0_utc_ms`; an empty batch is a
  heartbeat. This is the recommended trigger: no extra connection.
* Push: the station WebSocket `GET /ws?token=<token>` (`view_data`) sends
  `{"ty": "LaunchClock", "data": {"kind", "anchor_timestamp_ms",
  "duration_ms"}}` on connect and on every change. It also carries all live
  telemetry (`TelemetryBatch` frames, several per second), which the client
  must read and discard.
* Otherwise polling `GET /api/launch_clock` at 2-4 Hz is fine.
