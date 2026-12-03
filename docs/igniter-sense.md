# Igniter sense telemetry

The actuator samples `Igniter_ADC` (PA2 / ADC1_IN3, regular scan rank 3) with the existing normal DMA scan. Acquisition continues in all states; safety evaluation and its existing Abort eligibility retain their original state gate. This feature never changes outputs and never confirms continuity; its only firing-related use is the display-only notification described under Fired confirmation.

The fitted schematic profile is ACS71240LLCBTR-045B5 powered at 3.3 V, with a unity TLV8811 buffer. Allegro specifies 4.5–5.5 V operation for this sensor variant. Calibrated amperes are therefore unavailable (`model_supply_mismatch`). ADC counts and signal volts remain useful electrical observations. Do not apply the nominal 5 V sensitivity, infer zero current, or infer current from an output command. Correcting the hardware requires checking the entire sensor/buffer/ADC range, rather than simply raising the sensor supply.

Signal voltage uses the existing VREFINT measurement and the actual factory 3.0 V calibration reference. Invalid calibration, reference ages over 6 seconds, or computed VDDA outside the G491 ADC operating range of 1.62–3.6 V leave voltage unavailable. ADC rail counts are explicitly marked. Invalid data never becomes a zero-ampere measurement.

## Application wire format

`AB_IGNITER_SENSE` is an application-hashed `UInt32[12]` type (106291377), reliable Off, priority 0, sent at most 5 Hz. No SDK reserved IDs or extra reliability protocol are introduced. Words are version, flags, boot low/high, accepted scan sequence, original sample uptime low/high, raw count, VDDA millivolts, sample age milliseconds, reference age milliseconds, hardware profile. Version 1 fixes the ADC full scale at 4095. Flags are sample valid=1, reference valid=2, saturated=4, calibrated current unsupported=8, ADC fault=16. Profile 1 identifies the schematic mismatch above. Publication retries do not advance the sample sequence or timestamp.

The ground station retains the exact raw packet and records derived `IGNITER_SENSE_SIGNAL` values (raw counts, signal volts, unavailable amperes, exact owner metadata) and `IGNITER_SENSE_STATUS` (freshness, ages, capability and owner/observation metadata). Original sample UTC is retained when known. Boot/sequence/uptime ownership, original monotonic age, received freshness and reset floors reject stale restamping; unknown clocks remain explicit. Old firmware without the type remains supported and shows no reported capability.

The Data tab provides a read-only Igniter sense panel plus separate ADC/voltage graphs, including a fallback tab for existing saved layouts. History stays labelled recorded; it never becomes a live electrical confirmation. Capability mismatch is persistent configuration information rather than a repeated global error. No special startup flags are required.

## Fired confirmation (information notification)

When an igniter fire is commanded and the sensed current then rises, the station raises one information notification, `Igniter fired: current rose to X A (estimated)`, through the ordinary notification path (`GET /api/notifications`, the live `Notification` WebSocket frame; `persistent: false`, no action). The app shows it as an information popup that auto-dismisses like every live notification. It is display only: it never gates, sequences, aborts or fires anything (`backend/src/igniter_fire_confirm.rs`).

- **Fire evidence** (any one arms the pairing; later evidence for the same fire extends it): the operator's Igniter command when it turns the igniter on, the HITL Igniter sequence command, a Launch or GroundStationLaunch dispatch, and the Actuator Board's umbilical status reporting its igniter output on.
- **Idle baseline**: the median of the fresh sense samples received in the 5 s before the evidence, at least 3 of them. The sensor's zero is not calibrated (see above), so only a change from the idle reading counts. Without a baseline no confirmation is raised.
- **Rise**: the estimated current differs from the baseline by at least 1.0 A on 2 consecutive fresh samples. 1.0 A is about 36 ADC counts (29 mV): many times the few counts of ADC and sensor noise, far above a continuity or idle current (milliamps), and well below a firing current (amperes; the firmware simulator models a 2.5 ohm igniter on the 14.8 V pack, about 6 A). Either polarity counts because the direction of the bidirectional sensor on the fitted board has not been measured. A single-sample spike, stale, rail or ADC-fault samples never confirm.
- **Window**: 16 s from the latest evidence: the AB starts its igniter 4.25 s after admitting a launch and holds it 10 s, plus margin. One notification per window. X is the largest rise above idle among the confirming samples.

- **Checked against the 2026-11-16 static fire** (recording `groundstation_recording_2026-11-17_00-59-46_065.db`; trimmed fixture `backend/src/test-fixtures/igniter-sense-static-fire-2026-11-16.json`, test `real_static_fire_confirms_with_margin_and_idle_never_does`). The sense stream ran at 4.9 Hz (median 201 ms). Idle sat at 2911 counts (2.44 V, not mid-rail, because of the 3.3 V supply), with 2903–2918 counts over 27 min: at most 0.28 A from the 5 s baseline on one sample, 0.19 A on two consecutive. The igniter current came on 4.29 s after the Launch dispatch and stayed for 25 samples (~5 s) until the igniter opened as the motor lit; it read 2.6–6.4 A above idle (96–232 counts), the weakest sample 2.6 times the threshold. The confirmation fires on the second sample, 4.49 s after the dispatch, reporting 5.3 A. Replaying fire evidence at every idle sample of that recording (5,532 windows) confirms nothing. The thresholds stand.

A fire without the rise raises nothing; no warning exists for that case. A current rise without any fire evidence raises nothing.

## ADC recovery

Timeout/error invalidates ownership before disabling only the regular ADC1 DMA channel. Reuse requires a finite HAL stop, actual ADC/DMA quiescence, channel/pending-IRQ clearing and bounded stale-semaphore drainage. Failure stays unavailable and does not rearm. Shared ADC2 is untouched. HAL's conversion stop and ADC disable have separate 5 ms and 2 ms timeout constants, with tick rounding; the entire stop is not described as a single 5 ms bound.

References: [Allegro ACS71240](https://www.allegromicro.com/-/media/files/datasheets/acs71240-datasheet.pdf), [ST STM32G491 datasheet](https://www.st.com/resource/en/datasheet/stm32g491me.pdf).
