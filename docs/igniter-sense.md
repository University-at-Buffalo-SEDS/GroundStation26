# Igniter sense telemetry

The actuator samples `Igniter_ADC` (PA2 / ADC1_IN3, regular scan rank 3) with the existing normal DMA scan. Acquisition continues in all states; safety evaluation and its existing Abort eligibility retain their original state gate. This feature never changes outputs and never confirms continuity; its only firing-related use is the display-only fire attempt reporting described under Fired confirmation.

The fitted schematic profile is ACS71240LLCBTR-045B5 powered at 3.3 V, with a unity TLV8811 buffer. Allegro specifies 4.5–5.5 V operation for this sensor variant, so the firmware reports calibrated amperes as unavailable (`model_supply_mismatch`) and sends ADC counts plus VDDA. The station derives an estimated current from them with the datasheet's nonratiometric scale and the board's measured zero (below); it has not been checked against a known current (an optional bench check is described below). Correcting the hardware requires checking the entire sensor/buffer/ADC range, rather than simply raising the sensor supply.

Signal voltage uses the existing VREFINT measurement and the actual factory 3.0 V calibration reference. Invalid calibration, reference ages over 6 seconds, or computed VDDA outside the G491 ADC operating range of 1.62–3.6 V leave voltage unavailable. ADC rail counts are explicitly marked. Invalid data never becomes a zero-ampere measurement.

## Estimated amperes

The station's `Current (estimated)` channel (`IGNITER_SENSE_SIGNAL` index 2, `backend/src/igniter_sense.rs`) is

```
volts = counts × VDDA / 4095            (VDDA from the packet; 3.439 V if its reference is unavailable)
amps  = (volts − 2.4447 V) / 0.0444 V/A
```

### Derivation

| Stage | Source | Value |
| --- | --- | --- |
| Current path | ActuatorBoard26 schematic, sheet Igniter_Circuit | +V_IGNITER (its own XT30, J7) → Q24 IRFR5305 → U10 IP+ (Igniter_IN) → IP− (Igniter_OUT) → arm key P7 → igniter P8 → ground. A firing current enters IP+, so the output rises. |
| Sensor | ACS71240 datasheet, -045B5 table (VCC = 5 V) | sensitivity 44.4 mV/A, zero-current output 2.5 V, offset error ±30 mV, sensitivity error ±5.5 %, output up to VCC − 0.3 V |
| Ratiometric? | datasheet, "Zero-Current Output Voltage": "Since the ACS71240 is a non-ratiometric part, these values will be stable over VCC variations" | No. 44.4 mV/A and 2.5 V are trimmed voltages, not fractions of VCC. |
| Below 4.5 V | datasheet | Not specified (no characterization or UVLO figure; only a power-on-reset state with a high-impedance output). |
| Buffer | U9 TLV8811, output tied to its inverting input | gain 1 |
| ADC | STM32G491 ADC1_IN3 (PA2), 12-bit, referenced to VDDA | counts = V × 4095 / VDDA; VDDA measured from VREFINT and sent in the packet: 3.434–3.443 V on this board |

Counts per amp = 4095 × 0.0444 / VDDA = **52.87 at VDDA 3.439 V** (55.10 at 3.300 V). Expected zero from the datasheet: 2.5 V = 4095 × 2.5 / 3.439 = 2977 counts (3102 at 3.300 V).

Measured zero: 2.4447 V, the median of 26,533 igniter-off samples in six GS recordings from 2026-11-06 to 2026-11-17 (2911 counts; standard deviation 1.5 counts = 1.7 mV = 0.04 A; extremes 2903–2918 counts), and still 2911 (median of 68,000 samples, 2906–2917) in the station's rolling segments of 2026-12-08. Per recording the median moved by under 1 mV. That is 55 mV under the 2.5 V trim (outside the ±30 mV specification, plausibly because of the 3.3 V supply), but it rules out a ratiometric output: VCC/2 on the 3.44 V rail would be 1.72 V (2048 counts). The sensor is therefore taken to keep its nonratiometric 44.4 mV/A, with the measured zero replacing the 2.5 V trim. If the datasheet's output swing (to VCC − 0.3 V) holds on the 3.44 V rail, readings stay linear to about (3.14 − 2.44) / 0.0444 ≈ 15 A; the largest recorded reading is 2.64 V.

Until 2026-12-08 the station used a ratiometric scale (44.4 mV/A per 5 V of supply, the supply cancelling: 4095 × 0.0444 / 5 = 36.36 counts/A). The datasheet contradicts that assumption, and it read 52.87 / 36.36 = 1.45 times too high. Until 2026-12-07 it also used VCC/2 as the zero and read the idle board as about 24 A.

### Cross-check against the recorded firing

The six legacy recordings on the GS Pi hold one igniter firing, the 2026-11-16 static fire (`groundstation_recording_2026-11-17_00-59-46_065.db`); the rolling segments from 2026-11-24 to 2026-12-08 (129 scanned) hold none. Baseline: the median of the 5 s before the igniter came on, 2911 counts (2.4438 V at VDDA 3.439 V).

| Sample (s after igniter on) | Counts | Rise (counts) | Rise (mV) | Estimate now | Old ratiometric estimate |
| --- | --- | --- | --- | --- | --- |
| 0.0 (first) | 3103 | 192 | 162 | 3.65 A | 5.28 A |
| 1.0 (weakest) | 3007 | 96 | 82 | 1.83 A | 2.64 A |
| 2.0 | 3068 | 157 | 133 | 2.99 A | 4.32 A |
| 3.6 | 3122 | 211 | 178 | 4.01 A | 5.80 A |
| 4.8 (last, before it opened) | 3143 | 232 | 196 | 4.41 A | 6.38 A |
| all 25 samples | 3007–3143 | 96–232, mean 176 | 82–196 | 1.83–4.41 A, mean 3.35 A | 2.64–6.38 A |

The load cannot be checked independently from the records: +V_IGNITER comes in on its own connector and is not measured (the fill-box battery, GB `BATTERY_VOLTAGE`/`BATTERY_CURRENT`, stayed at 14.11 V and 0.55–0.62 A through the firing, so it does not carry the igniter), and no igniter resistance is recorded or documented (the firmware simulator's 2.5 Ω is a modelling assumption). The FET (65 mΩ maximum on-resistance) and the sensor (1.2 mΩ) drop under 0.3 V at 4 A, so the current is the igniter supply voltage over the igniter-plus-harness resistance. The estimate of 1.8–4.4 A corresponds, for example, to a 12–16.8 V source behind 2.7–9 Ω; the old scale's 2.6–6.4 A to 1.9–6.5 Ω. Both are plausible, so the recorded firing cannot decide between them; the datasheet and the measured zero do. The reading rose through the burn (1.8 A at 1 s, 4.4 A at 4.8 s) instead of falling as a heating wire's current would; the records do not show why.

### Uncertainty

- Zero: ±0.05 A (idle noise and day-to-day drift over 11 days). Re-measure the idle count (igniter off) after any change to the sensor, its supply or the board, and update `ZERO_VOLTS`.
- Scale: the datasheet's ±5.5 % applies only at 4.5–5.5 V. The 55 mV (2.2 %) low zero suggests the out-of-spec part is close to its trim but does not prove the sensitivity, so treat the estimate as about ±15 %. The datasheet scale is the adopted value: no spare igniters are available for a bench check, and the fire confirmation uses rises far above the threshold, so it does not depend on the scale (checked at ±15 % under Fired confirmation).
- Optional bench check (only if a spare board or igniter becomes available): with the igniter replaced by a power resistor and a series ammeter, read the rise in counts at two currents (e.g. 2 A and 5 A) and set `SENSITIVITY_V_PER_A` to Δvolts / Δamps.
- The sensor's overcurrent FAULT (45 A) is far above a firing current.

The firmware simulator's sense model has its own idle level, so its estimated amperes can sit away from zero; the fired confirmation is unaffected, since it works on the rise above idle.

## Application wire format

`AB_IGNITER_SENSE` is an application-hashed `UInt32[12]` type (106291377), reliable Off, priority 0, sent at most 5 Hz. No SDK reserved IDs or extra reliability protocol are introduced. Words are version, flags, boot low/high, accepted scan sequence, original sample uptime low/high, raw count, VDDA millivolts, sample age milliseconds, reference age milliseconds, hardware profile. Version 1 fixes the ADC full scale at 4095. Flags are sample valid=1, reference valid=2, saturated=4, calibrated current unsupported=8, ADC fault=16. Profile 1 identifies the schematic mismatch above. Publication retries do not advance the sample sequence or timestamp.

The ground station retains the exact raw packet and records derived `IGNITER_SENSE_SIGNAL` values (raw counts, signal volts, estimated amperes, exact owner metadata) and `IGNITER_SENSE_STATUS` (freshness, ages, capability and owner/observation metadata). Original sample UTC is retained when known. Boot/sequence/uptime ownership, original monotonic age, received freshness and reset floors reject stale restamping; unknown clocks remain explicit. Old firmware without the type remains supported and shows no reported capability.

The Data tab provides a read-only Igniter sense panel plus separate ADC/voltage graphs, including a fallback tab for existing saved layouts. History stays labelled recorded; it never becomes a live electrical confirmation. Capability mismatch is persistent configuration information rather than a repeated global error. No special startup flags are required.

## Fired confirmation (fire attempts and their outcome)

Every igniter fire attempt is reported, and ends in exactly one outcome. Each report is one station journal line (`log`), one information notification through the ordinary notification path (`GET /api/notifications` for Notification Center, the live `Notification` WebSocket frame for the popup; `persistent: false`, no action, auto-dismisses like every live notification) and one row in the recording's `messages` table (carried into event captures, ranges and replay bundles, and the live flight review log). It is display and record only: it never gates, sequences, aborts or fires anything (`backend/src/igniter_fire_confirm.rs`).

| Outcome | When | Text | Journal level |
| --- | --- | --- | --- |
| Sent | fire evidence outside an open window | `Igniter fire attempt: <evidence>; watching the igniter current for 16 s` (without an idle baseline: `...; no igniter current readings before it, so the current cannot be checked`) | info |
| Current seen | the rise below, inside the window | `Igniter fired: current rose to X A (estimated)` | info |
| No current seen | the window ends without the rise | `Igniter fire attempted, no current seen: largest change from idle Y A (estimated); 1.0 A on 2 consecutive samples needed`; without readings: `Igniter fire attempted, current not checked: no igniter current readings before the attempt` (or `... during the attempt`) | warning |

`<evidence>` is `Igniter command sent`, `Igniter sequence command sent`, `Launch command sent` or `Actuator Board reports the igniter on`. The raw sense rows (`IGNITER_SENSE_SIGNAL`, `IGNITER_SENSE_STATUS`, the wire `AB_IGNITER_SENSE`) and the Actuator Board's igniter output state (umbilical status) are recorded as well, so a review can recheck any outcome.

- **Fire evidence** (any one arms a window; later evidence for the same fire extends it and reports nothing new): the operator's Igniter command when it turns the igniter on, the HITL Igniter sequence command, a Launch or GroundStationLaunch dispatch, and the Actuator Board's umbilical status reporting its igniter output on.
- **Idle baseline**: the median of the fresh sense samples received in the 5 s before the evidence, at least 3 of them. The sensor's zero is not calibrated (see above), so only a change from the idle reading counts. Without a baseline no confirmation is possible, and the attempt says so.
- **Rise**: the estimated current differs from the baseline by at least 1.0 A on 2 consecutive fresh samples. 1.0 A is about 53 ADC counts (44 mV): many times the few counts of ADC and sensor noise, far above a continuity or idle current (milliamps), and well below a firing current (amperes; the static fire read 1.8–4.4 A). Either polarity counts: the static fire read a rise, matching the schematic (current into IP+), but a reworked or rewired sensor may read the other way. A single-sample spike, stale, rail or ADC-fault samples never confirm.
- **Window**: 16 s from the latest evidence: the AB starts its igniter 4.25 s after admitting a launch and holds it 10 s, plus margin. One outcome per window. Evidence after a confirmation (typically the AB reporting the igniter it was told to fire) stays in the confirmed window, so it never takes a new baseline with the current on. X is the largest rise above idle among the confirming samples; Y the largest change from idle of any fresh sample in the window. The "no current seen" outcome is raised by the next sense sample after the window or, if the stream has stopped, by the station's heartbeat tick (at most 0.5 s later).

- **Checked against the 2026-11-16 static fire** (recording `groundstation_recording_2026-11-17_00-59-46_065.db`; trimmed fixture `backend/src/test-fixtures/igniter-sense-static-fire-2026-11-16.json`, tests `real_static_fire_confirms_with_margin_and_idle_never_does` and `real_static_fire_holds_for_a_15_percent_scale_error_either_way`). The sense stream ran at 4.9 Hz (median 201 ms). Idle sat at 2911 counts (2.44 V) with 2903–2918 counts over 27 min: at most 0.19 A from the 5 s baseline on one sample. The igniter current came on 4.29 s after the Launch dispatch and stayed for 25 samples (~5 s) until the igniter opened as the motor lit; it read 1.8–4.4 A above idle (96–232 counts, see the table above), the weakest sample 1.8 times the threshold. The confirmation fires on the second sample, 4.49 s after the dispatch, reporting 3.6 A. Replaying fire evidence at every idle sample of the fixture's 2 min idle stretch (596 windows; the offline analysis did the same for all 5,532 idle samples of the recording) confirms nothing: each ends as "no current seen". The thresholds stand. (With the old ratiometric scale the same samples read 2.6–6.4 A and the notice said 5.3 A.)
- **Scale error**: the threshold is fixed in amperes and the scale moves fire and idle alike, so it is not fragile. With the counts-to-amperes scale ×0.85 / ×1.00 / ×1.15 the weakest fire sample is 1.54 / 1.82 / 2.09 A (1.5 / 1.8 / 2.1 times the threshold) and the largest idle change in any full window 0.16 / 0.19 / 0.22 A; the fire confirms on the same second sample at every scale. The fire would go unconfirmed only if the estimate read 45 % low (weakest 96 counts against 52.9 counts per ampere), and idle would confirm only if it read about five times high.
- **Firmware simulator**: its AB sense model (FirmwareSimulator `src/bay/native_plant.rs`) reads 20 counts with the igniter off and 3000 with its drive on, at VDDA 3.000 V: a 49 A estimated rise from its own idle, confirmed on the second sample (test `firmware_sim_igniter_sense_confirms_the_fire_and_records_the_attempt`). With the plant fault `igniter_open` the current never rises and the attempt ends as "no current seen".

A current rise without any fire evidence raises nothing.

## ADC recovery

Timeout/error invalidates ownership before disabling only the regular ADC1 DMA channel. Reuse requires a finite HAL stop, actual ADC/DMA quiescence, channel/pending-IRQ clearing and bounded stale-semaphore drainage. Failure stays unavailable and does not rearm. Shared ADC2 is untouched. HAL's conversion stop and ADC disable have separate 5 ms and 2 ms timeout constants, with tick rounding; the entire stop is not described as a single 5 ms bound.

References: [Allegro ACS71240](https://www.allegromicro.com/-/media/files/datasheets/acs71240-datasheet.pdf), [ST STM32G491 datasheet](https://www.st.com/resource/en/datasheet/stm32g491me.pdf).
