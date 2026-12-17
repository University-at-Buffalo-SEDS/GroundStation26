# Calibration re-zero

Re-zero sets a new zero for one calibration channel from the live stream
without redoing the calibration routine. Only `zero_raw` changes: the fit,
the points, the span and the MCP reference stamp are kept. A channel reads
`base(raw) - base(zero_raw)`, so the curve shifts and keeps its shape: the
new zero reads 0 and the slope is unchanged.

## What the points and the fit mean after a re-zero

The points and the fit stay as they were captured: the fit is still the fit
of those points, in the cell's reading at calibration time. A re-zero
changes what every reading is measured from. The fit reads `base(zero_raw)`
at the new zero, the **re-zero offset**, and the live reading subtracts it
everywhere. For a linear fit the live reading is `m·(raw − zero_raw)`, the
same as `m·raw + (b − base(zero_raw))`. Each point's raw reading now reads
its known load minus the offset. So after a re-zero at the empty cell,
the offset is how far the cell's empty reading moved since the calibration,
in kg. Readings are 0 kg at the current empty reading, as intended.

Example (50 kg cell on P6, December 2026): fit `m = 14693.906 kg/V`,
`b = −28.6865 kg` through six points, re-zeroed at 2.3790 mV, where the fit
reads 6.27 kg. Live reads 0 kg at 2.3790 mV, and the 2.46 kg point's reading
(2.1049 mV) reads −4.03 kg now: the empty reading moved 0.427 mV (6.27 kg)
since the calibration. The DAQ subtracts the same `c[6] = base(zero_raw)`.

## Points and the zero

A re-zero, the automatic zero before fill or Launch and a captured zero all
move only `zero_raw`. The points and the fit are never rewritten, so a
reading changes only by the zero's own move (`base(raw) - base(zero_raw)`),
for linear and polynomial fits alike. Instead each point
keeps the zero it was captured against, `points[].zero_raw_ref` (the
channel's `zero_raw` at the capture), and everything that uses the points
moves them into the current zero's reference first
(`loadcell/point_reference.rs`):

    raw_now = raw + (zero_raw - reference)

where `reference` is the point's `zero_raw_ref`, or for a point without one
(captured before the field existed) **where the stored fit reads 0**
(`fit_root`: `-b/m` for a linear fit; for a polynomial the crossing nearest
the zero within twice the span of the points and zero). If the fit does not
cross 0 there, the point has no reference and is used as stored; the
calibration page says so.

- A **refit** (`refit_channel` via `points_for_channel`, and the
  calibration page's own refit) uses `raw_now` for every point plus the zero
  as a 0 point. Before a refit, or before a point is captured into a channel,
  the points without a reference are given the one they have under the
  current fit (`stamp_points`): a new fit has a new root, and the points must
  not move with it. So refitting the same points twice gives the same fit.
- A **captured point** (`capture_span`, the calibration page) gets
  `zero_raw_ref` = the zero it was captured against.
- An **editor save** that sends back points without `zero_raw_ref` keeps the
  reference each unchanged point (same known value and reading) had in the
  station's copy (`stamp_from`), in the load-cell and the HTFP store.
- A **file loads unchanged**: nothing is migrated or rewritten.

Example (50 kg cell on P6, December 2026, the Pi's file with no
`zero_raw_ref` and no `zero_changed_ms`): fit `m = 14693.906 kg/V`,
`b = −28.6865 kg`, zero 2.3790 mV. The fit reads 0 at 1.9523 mV, so its six
points are 0.4268 mV (6.271 kg) behind the zero and a refit moves them up by
that: 14693.906 kg/V again. Before this, a refit put the zero next to points
6.27 kg away and gave 16578 kg/V (12.8% steep). Live it reads 0 kg at
2.3790 mV and the 2.46 kg point's stored reading (2.1049 mV) reads −4.03 kg.

The same holds after any mix: KG1000 captured at a 0.1 V zero, then an
automatic zero, a re-zero and another automatic zero, refits at its
calibration slope (`point_reference_tests.rs`).

## Drift since the calibration

The **drift** of a channel is how far, in its units, the current zero is
from the zeros its points were captured against, on the current fit:

    drift = base(zero_raw) - mean over the points of base(reference)

(the calibration page computes it; `base` is the fit, `reference` as above;
points without a reference count as 0). For the 50 kg cell above it is
6.271 kg. Re-zeros and automatic zeros change it; a refit of the same points
does not (their references do not change), and only points captured at the
current zero bring it down. Above the station parameter
`recalibrate_offset_kg` (default 2 kg, Settings > Ground Station >
Loadcells, [station-parameters.md](station-parameters.md)) the page suggests
recalibrating (`/api/calibration_config` `sensors[].recalibrate_offset`).

The calibration page draws everything in the live reference: the line is the
live curve `base(V) - base(zero_raw)`, the zero is where it reads 0, and each
point is drawn at `raw_now`. It names the move ("Points captured 0.4268 mV
(6.271 kg) below the current zero: drawn and refitted there") and lists each
point's error on the drawn line and what its stored reading reads now.

`zero_changed_ms` on the channel (station wall clock, omitted when unset)
dates the last re-zero or undo. A zero captured for a calibration
(`capture_zero`, the automatic zero) clears it. It is information only: no
reading, fit or reference uses it.

Code: `backend/src/calibration_rezero.rs` (measurement, previews, history),
`calibration_rezero/guards.rs` (owners), `calibration_rezero/routes.rs`
(stores and HTTP), `loadcell/point_reference.rs` (point references, refit
mapping). Tests: `calibration_rezero/tests.rs`,
`loadcell/point_reference_tests.rs`.

## Which channels

Every sensor the calibration config (`/api/calibration_config`) marks
`"rezero": true`; the shipped config marks all of them (KG1000, KG50, the ox
tank PT `IADC`, the DAQ chamber PT `CHAMBER_PT`, `htfp_kg1000`, `htfp_kg50`,
`htfp_pt`). The endpoint is the sensor's store endpoint plus `/rezero`:

| Store | Endpoint |
| --- | --- |
| load-cell calibration (no `store`) | `POST /api/calibration/rezero` |
| HTFP (`store.id` `htfp`) | `POST /api/calibration/htfp/rezero` |

Permission: as every calibration save, `view_data` plus calibration edit
access (`403` otherwise). Load-cell store writes also take the operator
admission like its other saves (`409` while recovery admission is closed).

## The measurement

The station averages the sensor's own live stream (`data_type` from
`sender_id`, the rows the calibration tab captures; KG50 follows the selected
50 kg input) from the telemetry cache:

- window: the last **2 s** (`WINDOW_MS`), about 100 KG1000 samples (50 Hz),
  40 KG50 samples (20 Hz) or 100 HTFP 20 ms means;
- at least **10** samples (`MIN_SAMPLES`), the newest at most **500 ms** old
  (`FRESH_MS`);
- load-cell store: the DAQ ADC temperature correction is applied exactly as
  `capture_zero` applies it (a no-op while no thermal term is saved).

## Requests

All three are `POST` with `action`:

```json
{"action": "preview", "sensor_id": "KG1000"}
```

measures and saves nothing. Reply:

```json
{"preview_id": "19b2…-4", "sensor_id": "KG1000", "channel": "ch1", "store": "loadcell",
 "revision": 40, "previous_zero_raw": 0.01, "zero_raw": 0.012,
 "reading_before": 10.0, "previous_zero_reading_after": -10.0,
 "raw_unit": "V", "unit": "kg", "samples": 100, "window_ms": 2000,
 "first_sample_ms": 0, "last_sample_ms": 0, "expires_ms": 0, "mcp_vref_v": 2.2}
```

`reading_before` is what the channel reads at the new zero with the current
calibration (the offset the re-zero removes); `previous_zero_reading_after`
what the old zero reads afterwards.

```json
{"action": "apply", "sensor_id": "KG1000", "preview_id": "19b2…-4"}
```

saves exactly the previewed zero, once, within 60 s (`PREVIEW_TTL_MS`), and
only while the store is still at the preview's revision (`409` otherwise:
measure again).

```json
{"action": "undo", "sensor_id": "KG1000", "revision": 41,
 "from_zero_raw": 0.012, "to_zero_raw": 0.01}
```

puts the previous zero back (`to_zero_raw` null: no zero). Refused unless the
store is at `revision` and the channel's zero is still `from_zero_raw` (`428`
without `revision`). An undo is a new save with a new revision, never the old
revision number again.

`apply` and `undo` answer the change:

```json
{"kind": "zero", "action": "rezero", "sensor_id": "KG1000", "channel": "ch1",
 "store": "loadcell", "previous_zero_raw": 0.01, "zero_raw": 0.012,
 "previous_revision": 40, "revision": 41, "at_ms": 1765000000000, "by": "op",
 "samples": 100, "window_ms": 2000, "calibration": { ...the channel as saved... }}
```

`warning` is present when the save succeeded but the DAQ publish did not
(board config sync sends it once the DAQ is reachable).

## Guards

Each refusal names the reason and says nothing was changed:

| Guard | Status |
| --- | --- |
| sensor not listed now (not configured, or its hardware not paired) | 404 |
| not re-zeroable here, or belongs to the other store | 409 |
| channel without a calibration (no usable fit) | 409 |
| DAQ chamber PT set as not installed | 409 |
| faulted: an over-range sample, a sample without a value, a load cell at the ADC/amplifier rail | 409 |
| no fresh live sample, or fewer than 10 in the window | 409 |
| MCP3564R reference changed during or after the samples, or the channel is not at the current reference | 409 |
| thermal correction saved but no fresh DAQ ADC temperature | 409 |
| launch countdown (T-minus), or the fire window T0 - 3 s .. T0 + 20 s | 409 |
| fill work running or propellant loaded (`gse::mission_fill_activity`: nitrogen test, fill, pause, turbocharge, cold flow, Fill/Armed stage); GSE busy | 409 |
| an automatic zero (tare) capture of the same load cell is pending | 409 |

The launch guard covers every channel; the message names why the channel
matters, e.g. "Re-zero before the countdown: the 50 kg cell is the KG50
reference for load_kg during the burn." The countdown and fire window use
the launch clock's own time base (`procedure_clock`). The owner guards are
checked again when the preview is applied or an undo is saved.

## Revisions and followers

One re-zero is one save of its store, so one new revision:

- **Load-cell store**: `loadcell::save` (revision + 1), then one
  `publish_daq_calibration` and one `broadcast_fill_targets_snapshot`. An
  editor that loaded the previous revision is refused (`409`) on its next
  save, the same as after any other save; the calibration tab reloads after a
  re-zero. The KG50 DAQ coefficients carry the tare as `c[6] = base(zero_raw)`,
  so the DAQ applies the new zero through the existing publish path.
- **HTFP store**: the next HTFP revision (`htfp_calibration_revision` in
  ingest replies and the status). The HTFP refetches
  `GET /api/ingest/live/HTFP/calibration` on the changed revision and sees the
  new `zero_raw` with the same fit, so the same usability. Nothing goes to the
  DAQ and the load-cell revision does not move.

## Tare, automatic zero and the mass signature

There is one zero per channel. The automatic zero before fill or Launch
(`auto_zero.rs`, `commit_tare_captured`) and `capture_zero` set the same
`zero_raw` (`loadcell::capture_zero`); there is no separate tare offset
layer, so a re-zero and a tare can never both apply. The last one saved is
the zero:

- a re-zero is refused while an automatic zero of that load cell is pending;
- an automatic zero that began before a re-zero is refused by its own check
  ("Calibration changed during automatic zero; retry") because the
  calibration it captured against changed.

`gse::mass_calibration_signature` is a hash of the whole load-cell document,
so a re-zero changes it like any calibration save, and Turbocharge evidence
bound to the old calibration is rebound. Because a re-zero is refused while
fill work runs or propellant is loaded, it never changes the mass
calibration under a running sequence.

## calibration_history

Each re-zero and undo writes one `calibration_history` row in the current
recording with `sender_id` `GS_CALIBRATION`, the sensor id, and
`config_json = {"change": <the change above>}` (`kind` `zero`, not a full
calibration). Reports and replay look rows up by the sample's sender (`DAQ`,
...), so these rows never replace a calibration snapshot; the periodic
per-sender snapshot records the new calibration as usual.
