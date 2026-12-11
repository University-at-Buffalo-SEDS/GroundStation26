# Live diagrams

The dashboard's **Live diagrams** tab draws P&ID-style views from live
telemetry: **one combined view per station mode**, opened automatically from
the station mode, plus the system overview. The operator can still pick another
view; a change of station mode returns to the new mode's view. Every view can
be shown **full screen**. The audience programme can show the same views
(delayed with the video).

| View | File | Station modes | Shows |
| --- | --- | --- | --- |
| Flight: fill system and vehicle on the pad | `backend/layout/diagrams/flight.json` | normal, HITL, testing | The fill system (bottles, N2 and N2O regulators, AB solenoids, fill manifold, QD, run tank, VB vent/dump/main valves; tank PT, fill level, igniter, fill battery) with the **KG50 under the motor** (fill mass). The vehicle's AV bay: FC, PB, RF on the AV CAN bus; radio to the GS and RRLS; the data the FC uses ([FC inputs](#fc-inputs)): its own IMU and barometer, GPS from the RF board; estimator, FC phase, pyro channels, underglow/buzzer, FC SD; the vehicle drawn to scale. The station side: the [link health](#link-health) of the fill system (umbilical), the AV bay (radio) and the RRLS (link and relay). No KG1000 and no chamber PT. |
| Test fire: fill system and motor on the stand | `test_fire.json` | test fire | The same fill system, and the motor on the stand: the **KG50** (hanging vehicle), the **KG1000** (thrust, in kg and × g in N) and the **chamber PT** (with "installed"). The fill system's link health. No AV bay. |
| Integrated ground test: stand and rocket | `ground_test.json` | integrated ground test | The test-fire view, plus the same vehicle side as the flight view, taken from `flight.json` with [`include`](#include): the rocket's AV bay (FC with its IMU and barometer, GPS from the RF board, estimator, pyro channels, underglow/buzzer, FC SD, ground-test mode, PB and RF on the AV CAN bus) and the station side (radio to the GS and RRLS, link health of the fill system, AV bay and RRLS). The rocket on the ground is drawn beside them with its FC phase and, while the test runs, the simulated altitude. Shown in and out of a ground test; while one runs the bay and rocket frames are labelled SIMULATED (see [Provenance](#provenance)). |
| System overview | `network.json` | any (picked by hand) | GS, RRLS, Pico-Fi, gateway, fill and AV CAN buses, every board, with live board health and the link health of the fill system, AV bay and RRLS. |

The overview stays a separate view rather than being folded into each mode
view: board and link health for the whole system is a secondary question, and
the mode views already show each board they depend on (AB, GW, DAQ, VB; FC, PB,
RF) as live status chips.

### Mode to view

The layout chooses. Each layout file maps station modes to views:

```json
"live_diagrams": {"normal": "flight", "testing": "flight", "integrated_ground_test": "ground_test"}
```

`layout.json` serves normal, testing and IGT; `layout_hitl.json` maps `hitl`;
`layout_test_fire.json` maps `test_fire`. The served layout (`GET /api/layout`)
carries the view for the mode it is served in as `live_diagram`. A mode the map
does not list gets the built-in default (`diagrams::default_view`, the same as
the table above). A replay of a recording made in another mode gets that mode's
layout, and so its view.

A layout without `live_diagram` (an older station, an older replay bundle) is
still shown correctly: the dashboard picks the view from `test_fire_mode` and
the IGT status. Old per-system ids still resolve: `fill` and `av_bay` show
`flight`, `stand` shows `ground_test`.

### Full screen

Each view has a **Full screen** button. On the web, the desktop app and
Android it uses the Fullscreen API on the diagram (prefixed on Safari). Where
the platform has none for elements (an iPhone) or refuses it, the diagram
covers the whole viewport instead. **Esc**, the platform's own exit and
**Exit full screen** all leave. The SVG scales to fill the screen and stays
crisp and live. The programme page has the same button, shown only while the
pointer moves, so a captured programme never shows it.

Outside full screen the dashboard keeps the diagram readable: it fits the
panel's width, scrolls when it is taller than the panel, and on a phone shows
a summary of the link health and key values above it (see `priority` below).

Client side: Seds-Ground-Station-Frontend `src/telemetry_dashboard/live_diagrams/`
(`docs/live-diagrams.md` there).

## Editing a topology

The files are declarative JSON. Edit a file when the plumbing or the bay
changes. The station serves the files from `GET /api/diagrams` (ViewData). No
rebuild is needed.

### Changes on the station

`GET /api/definitions/version` (ViewData) answers a content hash of the layout and
of the diagrams the station serves now (`definitions::current`). An open dashboard
polls it every 10 s while the page shows; when the diagrams' hash changes it reads
`GET /api/diagrams` again and rebuilds only a view whose topology changed. So an
edited file, or a regulator set pressure changed in Settings, shows within about
10 s without a reload, and an unchanged station keeps its diagram built once with
values updated in place. A changed layout hash reads the layout again as after a
mode switch. The app's Reload button starts the app over (a page reload in the
browser, a fresh document in the native apps) and reads everything again.

- `GS_DIAGRAMS_DIR` overrides the directory.
- The file name must equal the topology `id`.
- The station checks the structure (`diagrams::check`): schema, unique ids, and that every edge's nodes and valves exist. A failing file is reported in `errors` and not served.
- The three mode views repeat the fill system; edit it in all three (the tests check that they carry the same valves and fill elements).
- The vehicle side is not repeated: `ground_test.json` takes the flight view's `bay` and `station` frames with `include`, so an edit to the AV bay in `flight.json` shows in both.
- The client validates fully (`live_diagrams::topology::validate`) and falls back to its bundled copy of any file that fails.
- Keep the client copies (`src/telemetry_dashboard/live_diagrams/topologies/`) identical to these files.

### Schema 1

```json
{
  "schema": 1, "id": "fill", "title": "Fill system", "description": "…",
  "view_box": [0, 0, 1200, 660], "stale_ms": 5000,
  "sources": ["repo paths the topology was derived from"],
  "fluids":  [{"id": "n2", "label": "Nitrogen gas", "slot": 2, "dashed": true}],
  "frames":  [{"id": "ground", "label": "…", "x": 16, "y": 48, "w": 560, "h": 596, "when": "igt"}],
  "nodes":   [{"id": "tank", "kind": "tank", "label": "Run tank", "x": 680, "y": 160, "w": 130, "h": 300,
               "pressure": {"telemetry": "PRESSURE_TRANSDUCER_CALIBRATED", "sender": "VB"},
               "level": {"telemetry": "LOADCELL_FILL_PERCENT"}}],
  "valves":  [{"id": "qd", "label": "Quick disconnect", "x": 586, "y": 308, "kind": "qd",
               "state": {"telemetry": "VALVE_STATE", "index": 6}, "open_when": "low",
               "command": "RetractPlumbing", "open_text": "Connected", "closed_text": "Disconnected"}],
  "edges":   [{"id": "fill_line", "from": "manifold", "to": "tank", "through": ["qd"], "fluid": "inherit",
               "points": [[456, 308], [680, 308]], "min_dp_psi": 5}],
  "readings":[{"id": "tank_pt", "label": "Tank PT (VB)", "x": 830, "y": 170,
               "value": {"telemetry": "PRESSURE_TRANSDUCER_CALIBRATED", "sender": "VB"},
               "unit": "psi", "precision": 0, "warn_above": 850, "priority": 4}]
}
```

**Readings** may carry `priority`: the reading's rank among the key values a
phone shows in a summary above the diagram, lowest first (at most 12). The
summary also lists every reading bound to `link:ID`. The client names no
readings of its own, so the files decide what a phone summarises: the flight
state and phases, the tank and chamber pressures, the fill mass and level,
thrust and the batteries. A file without priorities gets its readings with a
warning limit, then its text states.

**Size.** The client draws only the part of `view_box` the view uses now (the
visible frames and elements), fits it to the panel's width and keeps a
readable scale (it scrolls rather than shrink the labels). Keep the frames
compact: an empty column costs every label on screen. The flight view keeps
its rocket in the top row, beside the vehicle frame, so the view is 1400 wide.

**Frames** may carry `"vehicle": {"x", "y", "w", "h", "highlight": ["avionics"]}`:
the station's vehicle (docs/vehicle-geometry.md) drawn nose up, true to scale, centred
in that box, with the sections of the listed roles highlighted and the separations
marked. The stand's IGT frame and the AV-bay view's `vehicle` frame use it.

**Node kinds.** `bottle`, `regulator`, `junction`, `tank`, `chamber`,
`atmosphere`, `board`, `sensor`, `battery`, `station`, `bus`, `load_cell`,
`pyro` and `output`.

- A `junction` has exactly one outgoing pipe.
- Its outgoing pipe may use `"fluid": "inherit"`.

**Node fields.**

- `pressure`: drives the flow rule.
- `fallback_psi`: used when `pressure` has no fresh value. The chamber's `0` means it is open to the atmosphere through the nozzle.
- `level`: liquid level, 0–100 %.
- `status`: online.

**Valve kinds.** `solenoid`, `servo`, `qd` and `manual`.

- A `manual` valve is a hand valve the station does not monitor. It has no `state` and counts as open.
- `open_when: "low"` inverts the value. The QD reports "retracted".
- `command` names the action-policy control. Its `requested` field is the commanded position.

**Edge kinds.** `pipe` (default), `can`, `radio`, `uart`, `spi`, `ethernet`,
`power` and `mechanical`. Data links (`can`, `radio`, `uart`, `spi`,
`ethernet`) animate while up.

- Only pipes carry a `fluid` and pass `through` valves.
- `follows` copies another pipe's flow (the bottle stub follows its branch).
- Links use `health`.

**Bindings.** Every value names exactly one source:

- `{"telemetry": TYPE, "sender"?: ID, "index"?: n, "scale"?: k}`: the latest row. Its age is the receipt age.
- Any binding may add `"stale_ms"`, which overrides the topology's (and a reading's) `stale_ms`. The flight view keeps the fill system at 5 s and gives the AV bay's radio data (boards, links, readings) 10 s.
- `{"constant": v, "assumed": true}`: a nominal value, drawn with "≈".
- `{"board": SENDER}`: up while the station hears the board.
- `{"control": CMD}`: the action policy's confirmed `actuated`.
- `{"status": KEY}`, one of:
  - `flight_state`, `fill_phase`, `fc_phase`
  - `estimator`, `estimator_rate_hz`
  - `igt_mode`
  - `pyro_drogue`, `pyro_main`, `pyro_continuity` (never reported; drawn "not reported by the FC")
  - `fc_sd`
  - `radio_rssi`
  - `provenance`
  - `topology:SENDER`
  - `link:ID`: a link the station judges (`fill`, `av_bay`, `rrls`, `rrls_relay`; [link health](#link-health)). A reading shows its state and summary; a node or link is up while it is fresh, down while stale or lost, and neither while idle or unknown. The station's limits apply, not `stale_ms`.

**`when`.** `"igt"` or `"not_igt"` shows an element only in (or outside) an
integrated ground test. The flag is the station's (the IGT status), never a
mode id in the client.

### Include

A view can take whole frames of another view instead of repeating them:

```json
"include": [{"view": "flight", "frames": ["bay", "station"]}]
```

From the named view the station copies the named frames, every node, valve and
reading whose `x, y` lies inside one of them, and every edge that touches a
copied node once both its ends and its valves exist in the result (the
umbilical `gs_fill` from the stand's GW to the copied GS). Positions are kept,
so the frames sit where they do in the source view. An id the including view
has itself wins and is not copied: `ground_test.json` gives its own `bay`
frames (one per IGT state) to relabel the copied bay. The source view must not
include others; an unknown view or frame is reported in `errors` and the view
is not served. `GET /api/diagrams` serves the expanded view without `include`
(`diagrams::expand_includes`), so the dashboard and the programme draw it
whole; the client expands its bundled copies the same way.

## State rules

These are implemented twice, identically:

- dashboard: `live_diagrams/derive.rs`;
- programme: `station_ui/scripts/program-diagram.js`.

Both are tested on the same topology, by Rust unit tests and
`tests/station-program-diagram.test.cjs`.

- **Valve.**
  - Open or closed comes from the confirmed telemetry (`VALVE_STATE`, the station's confirmed umbilical states).
  - While a command is pending, the action policy carries `requested`, and a `requested` that differs from the confirmed state is drawn **pending** (amber, dashed).
  - A running QD retraction is drawn pending as well.
  - Older than `stale_ms`: **stale**, grey, with its age and the last state.
  - Never reported: **unknown**.
- **Pipe.**
  - Flows only when every valve on its path is open AND the upstream pressure exceeds the downstream pressure by `min_dp_psi`.
  - A pipe into a junction is judged against the junction's outgoing valves and its destination.
  - **Blocked** (faded) when a valve is closed. A pending open from a closed valve is still closed.
  - **Unknown** (grey dashes, never animated) when a valve or pressure is stale or missing.
  - **Static** (solid, not animated) when the path is open with no differential.
- **Fluid.** A junction's outgoing pipe carries the fluids flowing in. Both supplies flowing draws two colours.
- **Link.** Up when its board is fresh (data links animate). Down, with "not heard for N s", when stale.
- **Reading.**
  - Stale readings grey out with "· N s ago".
  - `warn_above`/`warn_below` add ▲. The tank PT warns at the 850 psi default relief.

## Fill topology: sources

- Supply rule: FirmwareSimulator `src/bay/native_plant.rs` `Supply::paths`. Nitrous or nitrogen reaches the tank only with the AB valve open, the QD connected and the bottle open.
- Bottles and regulators: `docs/firmware-sim.md`.
  - Each bottle has its own regulator: `n2_reg` between the N2 bottle valve and the nitrogen solenoid, `n2o_reg` between the N2O bottle valve and the nitrous solenoid (pipes `n2o_supply`, which follows `n2o_branch`, and `n2o_branch`).
  - The regulator set pressures and the N2 bottle pressure are station parameters set in Settings > Ground Station > Fill & launch (`docs/backend/station-parameters.md`). The station fills them in when it serves the files: each regulator's sublabel ("set ≈N psi") and its drawn pressure, which is the set pressure but never above its bottle (the N2 bottle pressure; the N2O bottle's 745 psi). The files carry the defaults (N2 1000 psi, N2O 750 psi so drawn at 745 psi, N2 bottle ≈2200 psi), which is also what the dashboard's bundled copy draws.
  - The N2O vapour pressure is about 745 psi at 20 °C. All are drawn as assumed values.
  - The tank is 15.85 L (measured 967.45 in³). The vent passes vapour; the dump passes liquid from the bottom.
- Valve order: `VALVE_STATE` [pilot, normally-open (vent), dump, igniter, nitrogen, nitrous, retracted] (`telemetry_task/outputs.rs` `valve_state_values`).
- Pins:
  - AB `N2_SIG` PB13, `N20_SIG` PB14, `IGNITER_SIG` PB12.
  - VB pilot solenoid PB11.
  - VB vent and dump are servos.
- Relief: 850 psi relief and 950 psi abort, both defaults (`gse/overpressure.rs`).
- Not measured, so not drawn as live values:
  - supply line pressures;
  - fluid temperatures (the DAQ ADC die temperature is labelled as such);
  - umbilical continuity;
  - pyro continuity;
  - a magnetometer (the FC has none; [FC inputs](#fc-inputs));
  - the igniter current in amperes (unavailable: sensor supply mismatch, `docs/igniter-sense.md`).

## FC inputs

The flight view's AV bay draws what the flight computer actually has and
uses, from FlightComputer26 and RFBoard26:

| Data | Where it comes from | What the FC uses it for |
| --- | --- | --- |
| Accelerometer and gyro | BMI088 on the FC, SPI1 (`Core/Inc/accelerometer.h`, `gyroscope.h`) | ascent filter (attitude, vertical acceleration); sent as `IMU_DATA`, which the station splits into `ACCEL_DATA` and `GYRO_DATA` |
| Barometer | BMP390 on the FC, SPI1 (`Core/Inc/barometer.h`) | both filters (altitude); `BAROMETER_DATA` |
| GPS position | NEO-M9N on the RF board, SPI (`RFBoard26 Core/Src/neom9n_thread.c`); `GPS_DATA` to the FC over the AV CAN-FD bus (`FlightComputer26 Core/Src/distribution.c`, `process_gps_packet`) | descent filter (latitude, longitude; `Core/Src/kalman.c`) and the launch-rail reference |
| Station heartbeat, flight state, commands, ascent biases, underglow, buzzer | the station, over the radio and the RF board | flight logic |

There is no magnetometer and no GPS on the FC. The diagram draws the IMU and
barometer as SPI links to the FC, the GPS as an SPI link to the RF board (its
link is up while the RF board reports `GPS_STATUS`), and labels the FC's CAN
link "GPS from RF"; the GPS latitude and longitude readings are the RF board's
`GPS_DATA`. Vehicle speed is the station's estimate
(`telemetry_task/derived.rs`), labelled as such.

## Link health

The station judges its links to the systems it depends on
(`backend/src/link_health.rs`) and serves them as `link_health` in
`GET /api/network_topology` and the `NetworkTopology` websocket frame. Only
what it already tracks is used: the board ages behind the board cards
(`BoardStatus`) and the recovery radio's observed path
(`rrls::topology_observation`, the same as the topology's RRLS node). No
firmware message is added.

| `id` | Evidence | Fresh / stale / lost | Summary |
| --- | --- | --- | --- |
| `fill` | the newest of GW, VB, AB, DAQ (over the Pico-Fi umbilical) | ≤ 3 s / ≤ 12 s (the board cards' offline age) / older or never | `4/4 boards`, `3/4 boards`, `never heard` |
| `av_bay` | the newest of FC, RF, PB (radio, direct or relayed) | ≤ 3 s / ≤ 12 s / older or never | the same, plus `· direct` or `· via RRLS` while fresh |
| `rrls` | the RRLS's last verified exchange | ≤ 7.5 s (one missed station-state answer) / < 15 s (the topology's offline age) / older or never | `standby (direct radio)`, `relaying both ways`, `relaying downlink only`, `not relaying (requested)`, `not heard` |
| `rrls_relay` | whether the RRLS is relaying now | fresh while relaying, idle on standby, lost when the station asked for the relay and it is not relaying | `telemetry ↓ + commands ↑` (AV-bay telemetry down to the GS and GS commands up to the AV bay), `telemetry ↓ only`, `standby`, `requested, not relaying` |

A station without a recovery radio, or the RRLS itself, serves `rrls` and
`rrls_relay` as `unknown` with the reason. Each entry carries `age_ms` and
its limits (`stale_after_ms`, `lost_after_ms`); the dashboard ages the entry
itself between messages, so a link turns stale and then lost even while no
new message arrives. `detail` says which boards were heard when, and why the
relay last changed.

The views bind them with `{"status": "link:ID"}`: a reading shows
"Fresh · 4/4 boards", "Stale · 0/3 boards · 5 s ago" or
"Lost · not heard · 20 s ago" (lost in the critical colour); the flight view's
umbilical (GW to GS), RRLS station link and RRLS relay, and the network view's
RRLS links, follow the same states. A fresh link shows no age, so its text
does not change every second.

## Audience programme

The Stream Manager's camera layout, and each rundown scene, offer:

- `diagram-mode`: the view of the station's current mode
- `diagram-flight`
- `diagram-test_fire`
- `diagram-ground_test`
- `diagram-network`

A saved scene of the old set (`diagram-fill`, `diagram-av_bay`,
`diagram-stand`) shows its successor.

While such a scene can be selected, each 250 ms programme snapshot adds
`telemetry.diagram` (`diagrams::program_inputs`). It contains:

- the latest rows of the referenced types, with their ages;
- board freshness;
- valve controls (`actuated`, `requested`);
- station statuses, including `links` (each link's `state`, `summary` and
  `age_ms` as the station judged it at the snapshot; the programme does not
  re-age it).

Snapshots are delayed like the video. `/api/media-assets/program/state` adds the
scene's `diagram_topology`. The programme page draws it with
`/assets/program-diagram.js`, read-only, at 10 Hz. With no diagram scene
configured, nothing extra is computed.

## Provenance

The badge beside the title reads one of:

- **Live**
- **SIMULATED FIRMWARE**
- **SIMULATED**
- **IGT: FC flight data SIMULATED (replay)**
- **IGT: live fill and stand**

The existing SIMULATED and IGT banners stay on every view. The ground test
view draws the rocket as a separate body; its simulated altitude comes from
`SIM_BAROMETER_DATA`. While a ground test runs (the station's IGT flag) its
rocket and AV bay frames read SIMULATED: the FC flies a replayed flight, so
its phase, estimator and pyro decisions carry the station's SIMULATED
mark (its pyros fire for real), while the fill, the stand and the FC's raw IMU, barometer and
GPS rows stay real (`docs/integrated-ground-test.md` section 6.2). Outside a
ground test the same frames read plainly and the data is live.

## Load cells

- **KG50** (`LOADCELL_50_WEIGHT_KG`): in every mode view. In flight it sits under the motor and gives the fill mass; on the stand it carries the hanging vehicle.
- **KG1000** (`LOADCELL_WEIGHT_KG`, the 1000 kg thrust cell): test fire and the ground test only, in kg and as a force (× g, in N).
- **Chamber PT** (`COMBUSTION_CHAMBER_PRESSURE`, PX309-1KG5V): test fire and the ground test only. The flight view draws the chamber open to the atmosphere through the nozzle.

An ADC over-range channel shows `OVR` (or `−OVR`), never a number, in the
dashboard and the programme.
