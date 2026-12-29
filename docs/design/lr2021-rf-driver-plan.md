# LR2021 RF boards: discussion framework

Status: **for discussion, not a design decision.** There is no code and no
schematic change here. Every number marked *(est.)* is an estimate.

**Band (Rylan, 12-29):** the new RF board's link runs on the LR2021's
**high-frequency (HF) path in the 2.3 GHz range**. The sub-GHz path is not
used. Today's RFD900x radios stay on 900 MHz, unchanged. Every radio number
below is for the HF path, from the LR20xx datasheet Rev 2.2 (July 2026,
"DS" below). Numbers the datasheet does not give are marked
**PLACEHOLDER**.

The earlier detailed revision of this plan (commit 10ce6aeb) keeps the full
timing proofs, refusal tables and battery arithmetic. This page keeps what
the meeting needs.

Related documents:

- [`radio-link-classes.md`](radio-link-classes.md): the content-agnostic
  link design, shared by today's RFD900x boards and these new boards (pull
  API, framing, turn plan, Launch/ABORT change lists).
- [`lr2021-meeting-summary.md`](lr2021-meeting-summary.md): a one-page
  summary.
- The read-only board sketch `~/sim-scratch/lr2021-board-sketch.md`: pins,
  power and memory, with 26 hardware questions.

---

## 1. What we are building

**Three boards, one design.** They differ by provisioning and by the parts
fitted:

| Board | Role |
|---|---|
| Flight (rocket) | Leads each radio cycle; talks to the AV bay over CAN-FD |
| GS ground | Radio for the ground station; the host talks to it over USB as an ordinary SEDSnet link |
| RRLS ground | Same board at the RRLS |

**Main parts:**

- STM32H735 (550 MHz), HyperFlash plus **8 MB** HyperRAM, as on H7-Prototype;
- Semtech **LR2021** radio. The link uses its **HF path (2.3 GHz range)**;
  the sub-GHz path is unused. The HF path tunes **1500–2500 MHz** (DS
  Table 3-8: FRRF2 RFI_HF and FRRF4 RFO_HF 1500–2500 MHz; the synthesizer,
  FRANGE, covers 150–2500 MHz). So 2300–2310, 2390–2450 and 2400–2483.5 MHz
  are all in range. The datasheet characterises the HF path only at
  FRF = 2.45 GHz (DS §3.4 conditions), with a 2.4 GHz reference match (DS
  Table 7-6). Performance at 2.3 GHz, and the matching network for it, are
  open (to measure);
- RF switches, an external PA and LNA, and forward/reflected power detectors;
- a separate beacon transmit chain (DAC IF → PLL/mixer → PA) on the
  flight unit: **TX-only**, a last-resort locator that the team picks up by
  hand with a VNA. It is not a link and is **not used for coordination**
  (Rylan, msg576);
- dual-band GNSS with PPS;
- a 32 MHz TCXO powered from the LR2021.

**How it fits the network.**

- The radio driver only schedules the air: when to transmit, packing frames,
  and the PHY profile.
- SEDSnet decides what goes next (priority, batching, reliability, de-dup).
- The application decides policy, for example ABORT repeats and when to
  sleep.
- The driver never reads SEDSnet message types. This is the same rule as
  `radio-link-classes.md`.

**Today's RFD900x radios (900 MHz) stay in use until this design is done.**
An LR2021 cannot talk to an RFD900x over the air: the LR2021 link is on
2.3 GHz, and the RFD's hopping firmware is closed anyway. A mixed fleet
would need two networks bridged by SEDSnet (a node with both radios). That
is documented only; there is no bridge work.

---

## 2. Bring-up flow

1. **Power-on → LaunchCore.**
   - LaunchCore verifies the A/B image, with roll-back.
   - Signatures are Ed25519 today, moving to ML-DSA-44 with the PQ work.
   - LaunchCore never touches the radio or the PA.
   - The PA and LNA must be off in hardware by default.
2. **Board checks (SparkCore).**
   - A full HwTest image is run at the bench on request.
   - A short power-on self-test runs in the main image on every boot. It
     never transmits.
   - It covers clocks and the TCXO, memories, SD, CAN, rails, the LR2021
     (BUSY, IRQ, version), the switches in RX, the PA off with the detector
     floor, the beacon PLL lock, and GNSS traffic.
   - **Failure policy.** Anything that could transmit on the wrong band, at
     the wrong power or into a bad antenna **blocks TX**: clock, LR2021, PA
     rail, detector, switch or missing regional config. Everything else
     **degrades** the node and is reported.
3. **Radio start.**
   - The H7 boots on HSI. The TCXO comes up through the LR2021, then the H7
     switches to HSE.
   - Safe defaults: PA off, switches in RX.
   - Load the provisioned regional limits. With none, the radio is RX-only.
   - Start on the home profile and listen one full cycle before
     transmitting.
   - Join the mesh, then join SEDSnet.
   - The new image confirms itself only after it has been heard by a peer.

---

## 3. Driver vs scheduler

| Driver (per board) | Scheduler (shared with the RFD design) | SEDSnet / application |
|---|---|---|
| LR2021 setup, PHY profiles, front-end sequencing (switch → PA settle → TX), timestamps | the turn plan: root phase, one fixed safety reservation per node, an adaptive data region with yields | frame order, priority, batching, reliability, de-dup |
| forward/reflected power per TX, reported upward | packing several frames per air packet | ABORT repeat policy, sleep/wake decisions |
| sleep and duty cycle on command | N-node phases, join, early hand-over | which profile constraints apply in each flight phase (declared, not known to the driver) |

**Antenna faults.** The driver reports forward power, reflected power and
return loss, and the application reacts. The one local exception, a PA
self-protection back-off, is a question for the meeting.

---

## 4. Profile selection (the ladder)

**Modems.** FLRC, (G)FSK and LoRa are usable as links. **BPSK is TX-only on
the LR2021**, so it cannot carry a link between two LR2021s. On the HF path
(DS Rev 2.2):

- **LoRa:** SF5–SF12, BW up to 1000 kHz from 434 MHz to 2500 MHz (DS
  Table 3-8, BWLORA1). The settings include 125/250/500/1000 kHz and the
  SX1280-compatible 203.125/406.25/812.5 kHz (DS Table 9-3). Sensitivities
  at 2.4 GHz: DS Table 3-18.
- **FLRC:** 260–2600 kb/s raw, CR 3/4 (DS Table 18-1; 2.4 GHz
  sensitivities in DS Table 3-13).
- **(G)FSK:** 0.5–2000 kb/s from 433 MHz to 2.5 GHz (DS Table 3-8, BRFSK1).
  DS Table 3-14 gives FSK sensitivity only at 4.8 kb/s, so a GFSK ladder
  step has **no HF sensitivity figure** (PLACEHOLDER, to measure).
- BLE and O-QPSK PHYs exist on the HF path; not used.

**The ladder on the HF path (2.4 GHz datasheet figures)**, from fast to
robust:

| Step | Profile | Sensitivity, HF (DS) | 64 B air | 248 B air | Use |
|---|---|---|---|---|---|
| S0 | FLRC 1300 kb/s CR 3/4 | −101.5 dBm (T3-13) | 0.63 ms | 2.14 ms | close range, high rate |
| S1 | FLRC 650 kb/s CR 3/4 | −104 dBm (T3-13) | 1.26 ms | 4.28 ms | |
| S2 | FLRC 260 kb/s CR 3/4 | −108.5 dBm (T3-13) | 3.15 ms | 10.7 ms | |
| S3 | LoRa SF7/500 kHz | −118.5 dBm (T3-18) | 29.5 ms | 97.3 ms | **home profile** (fallback) |
| S4 | LoRa SF9/500 kHz | −124 dBm (T3-18) | 97.5 ms | 307.5 ms | failing link only |
| S5–S6 | LoRa SF11–12/500 kHz | −129.5 to −132.5 dBm (T3-18) | 0.33–0.62 s | 1.03–1.89 s | recovery only |

If LoRa at 500 kHz does not meet a band's minimum-bandwidth rule (see
Regulatory), the 812.5 kHz setting is the wider option:

| Profile | Sensitivity, HF (DS) | 64 B air | 248 B air |
|---|---|---|---|
| LoRa SF7/812.5 kHz | −116.5 dBm (T3-18 row "800 kHz") | 18.2 ms | 59.9 ms |
| LoRa SF9/812.5 kHz | −122.5 dBm (T3-18 row "800 kHz") | 60.0 ms | 189.2 ms |

How these numbers were obtained:

- **Sensitivities.** FLRC: DS Table 3-13, 1 % PER, 31 B packets, boosted RX
  gain (rx_boost = 7, +0.4 mA in HF, DS Table 3-7). LoRa: DS Table 3-18,
  1 % PER, 64 B payload, CR 4/5, default HF gain. Table 3-18 labels its rows
  1000/800/500/400/200 kHz. The "800 kHz" row is taken to be the 812.5 kHz
  setting (to confirm with Semtech). Against the old 915 MHz figures, the HF
  sensitivities are 2.5–3 dB worse for FLRC and 3–3.5 dB worse for LoRa.
- **Airtimes do not depend on the carrier**, so the profiles kept here have
  the same airtimes as on 915 MHz. They were recomputed for this revision:
  - LoRa: Semtech's standard time-on-air formula (the one in the SX126x
    datasheet; the LR20xx DS has none for LoRa). T_sym = 2^SF/BW (DS §9.1.5),
    preamble 8 + 4.25 symbols, payload symbols = 8 + max(⌈(8·PL − 4·SF +
    28 + 16·CRC − 20·IH)/(4·(SF − 2·DE))⌉·(CR + 4), 0), explicit header,
    CRC on, CR 4/5. Low-data-rate optimisation is off, since T_sym < 16 ms
    for every row.
  - FLRC: DS §18.3: (uncoded + ⌈(payload + CRC + 6 b tail)/CR⌉ bits) / raw
    rate, with 16 b AGC preamble (the minimum in DS Table 3-13), 21 b
    timing preamble, 32 b sync word, 16 b header and 32 b CRC.

**Key rules** (to confirm):

- **Measured both ways.** Margins come from RSSI, SNR and loss in both
  directions. GNSS range and velocity let the root step down early during
  ascent.
- **Hysteresis.** Step down fast; step up slowly (6 dB plus 10 s).
- **Switching.** It is authenticated: PROPOSE, ACK, COMMIT, with a short MAC
  from the PQ keys. Anyone who loses the root goes straight to the home
  profile. The root goes home if any listed node goes silent.
- **No switch in critical phases unless the link is failing.** The
  application declares the phases.
- **Only profiles that meet the safety bounds** are used in critical phases:
  ABORT latency, and the FC's 3 s ground timeout, which requires a cycle
  ≤ 500 ms. In practice that means S0–S3 (see the appendix; the bounds are
  unchanged on the HF path because the airtimes are).

**Regulatory: OPEN QUESTION (which band).** The earlier 902–928 MHz
§15.247 text no longer applies. Two candidates:

- **2.4 GHz ISM, 2400–2483.5 MHz, 47 CFR §15.247.** Digital modulation needs
  a 6 dB bandwidth ≥ 500 kHz (§15.247(a)(2)), with 1 W conducted
  (§15.247(b)(3)) and a PSD ≤ 8 dBm in any 3 kHz (§15.247(e)). Otherwise
  hopping: ≥ 15 channels, 0.4 s occupancy per 0.4 s × channel count
  (§15.247(a)(1)(iii)), 1 W with ≥ 75 non-overlapping channels, else
  0.125 W (§15.247(b)(1)). Antenna gain over 6 dBi cuts conducted power dB
  for dB (§15.247(b)(4)); fixed point-to-point links only 1 dB per 3 dB
  (§15.247(c)(1)(i)), which a moving rocket is not.
  - Which profiles qualify as digital modulation **must be measured**: FLRC
    260 kb/s has a 307 kHz modulation bandwidth (DS Table 18-1), so it would
    hop. FLRC 650 (740 kHz) and LoRa 500 kHz sit near the limit; LoRa
    812.5 kHz has more room.
  - Encryption is allowed, so the PQ plan's sealed traffic works as
    planned.
- **Amateur 13 cm, 2300–2310 and 2390–2450 MHz, Part 97** (§97.301; the
  segments still need checking against the current rule).
  - It needs a **licensed control operator** for every transmitting station
    and station identification.
  - **No encryption on air:** §97.113(a)(4) forbids "messages encoded for
    the purpose of obscuring their meaning". Authentication (MACs,
    signatures) does not obscure meaning and is generally taken as allowed.
  - **Impact on the PQ encryption plan:** that plan assumes sealed traffic.
    On Part 97 the link would carry **authenticated plaintext**. Sealing
    would need an auth-only mode, or it would be limited to a band where it
    is allowed. The link-control MAC (switching) is authentication only and
    is not affected.
  - 2.3 GHz is below the datasheet's 2.45 GHz characterisation point
    (above).

**Link power.** "2.4 GHz is +12 dBm, ground backhaul only" no longer holds:
the external PA sets the link power.

- The LR2021's HF PA gives at most **+12 dBm** (DS Table 3-22, TXOPHF;
  23 mA, DS Table 3-5). It programs in 0.5 dB steps over 63 steps (DS
  Table 3-22, TXPRNGHF), and it is the **drive level into the external PA**.
- The PA output, **P_PA, is a parameter**. It is a PLACEHOLDER until the
  part and its gain are known (hardware question 3). The band rules above
  cap it.
- Link budget = P_PA + antenna gains − path loss − cable losses against the
  HF sensitivities above. The margin examples in the detailed revision
  (10ce6aeb §4.2: 30 km, 0 dBi rocket, 10 dBi ground Yagi, 16–36.5 dB) are
  **PLACEHOLDERS (915 MHz values, to redo)** with P_PA and the 2.3 GHz
  antenna gains.

**2.4 GHz open items** (no numbers yet):

- **Path loss.** Free-space loss grows as 20·log₁₀(f), so about 8–8.6 dB more
  at 2.3–2.45 GHz than at 915 MHz for the same antenna gains. Antenna size
  and gain also change with the band. Redo the budget.
- **Antennas and ground plane.** The rocket antenna, its ground plane and
  the ground antenna have to be chosen for 2.3 GHz.
- **Wi-Fi coexistence** (ISM option). 2400–2483.5 MHz is shared with Wi-Fi
  and Bluetooth at the field. DS Table 3-18 gives LoRa blocking immunity
  (SF7, 812 kHz: 54 dB at ±2 MHz, 67 dB at ±10 MHz) and co-channel
  rejection, but the real interference has to be surveyed at the site.
  The 2300–2310 MHz amateur segment avoids Wi-Fi.

**Driver code.** Use Semtech's official LR20xx driver (Lora-net/usp). Its
licence is **Clear BSD**: permissive and GPL-compatible, but it **grants no
patent rights**.

---

## 5. Post-landing power options (B or C undecided)

**Decided (Rylan, msg576):**

- The main radio (the LR2021 link) is the **only link**, also after
  landing. Nothing coordinates through the beacon, and nothing wakes on it.
- The beacon is TX-only, on the rocket only: a last-resort locator, picked
  up by hand with a VNA. It is independent of options B and C.
- Option A (the ground transmits a beacon, the rocket listens) is
  **dropped**.

Both remaining options share these safety rules:

- sleep or power-down **only after landing**, in phases the application
  declares; **never pre-launch or in flight**;
- a missed wake **never** leads to deeper sleep;
- the location keeps being sent;
- sleep and wake commands are authenticated.

| | B: AirTag style | C: Power Board power-cycles the RF board |
|---|---|---|
| How | Rocket wakes, sends ID and position on the main radio, listens briefly on it for a ground reply, sleeps; the ground listens all the time | Same job as B, but between wake-ups the Power Board cuts the RF board's power completely |
| Rocket hardware | LR2021 only | LR2021 only; PB-switched supply |
| Locator beacon | separate, TX-only last resort; not part of the cycle | separate, TX-only last resort; not part of the cycle |
| What limits battery life | the board's sleep floor | the boot energy per cycle; no floor |
| Example life, 1000 mAh, 60 s period *(est.)* | about 3.5–13 days, depending on the floor | about 18 days |
| Time for the ground to reach the rocket | ≤ one period | ≤ one period + boot |

**Option C, as Rylan described it.**

- **The board remembers where it was.** A small saved record holds the mode,
  cycle count, schedule, last position and keys/epoch. It is
  double-buffered with a sequence number and CRC, so it survives a power cut
  mid-write.
- **On each power-up** (normal boot time is fine) the board does its job:
  GNSS fix, location report on the main radio, short listen window. It **saves a record to SD**, then
  asks the Power Board to cut its power for X seconds.
- **The sleep request** is an authenticated SEDSnet command. The Power Board
  checks its live phase, caps the duration, and **always** powers the board
  back up when its timer expires.
- **If anything goes wrong, the board stays on.**
- **During the listen window the ground can change** the period, or tell the
  board to stop sleeping.

**Board facts that shape both options:**

- The sleep floor is about 8–15 mA as drawn, about 1–2 mA with gating
  changes *(est.)*.
- Switching off 5V5 also cuts CAN and the voltage reference.
- The TCXO depends on the LR2021, so radio sleep stops the MCU's main clock,
  and any beacon-chain TX needs the LR2021 awake.

---

## 6. Hardware questions from the schematic review

From msg 957 and the sketch's section 7. These are the ones that affect the
radio plan:

1. **LR2021 hookup.** Which DIOs go to the MCU (IRQ, timestamp, TX trigger),
   which drive switches, and the reset type. Is SPI2 on PB12–PB15 and IRQ on
   PA0 OK?
2. **TCXO supply.** Keep it on the LR2021's LDO (the MCU clock depends on
   the radio) or give it an MCU-controlled supply?
3. **Front end.** The HMC7992 control lines; the PA and LNA parts, enables,
   bias and settle times; PA gain and current.
4. **Beacon chain.**
   - Answered (msg576): the flight unit transmits, TX-only, as a locator
     found by hand with a VNA; nothing receives it in the system. Still
     open: the band and the IF rate.
   - The H735 DAC is about 1 MSPS, not 10+ MSPS, and there is one DAC with
     two outputs. PA4 is taken by USB_FAULT, and the 12 V trim needs the
     other. Is an external DAC needed?
5. **GNSS.** Which module; the UART (move SWO from PA10 to PB3); PPS on
   PA15; a backup supply for hot starts after landing.
6. **Power detectors.** The part, its bandwidth, and two ADC channels.
7. **PA rail.** The 12V0 regulator is a buck, so the PA rail needs VIN above
   about 13 V. What VIN is guaranteed? Enable 12V0 only after its DAC trim is
   set.
8. **Missing pins and nets.**
   - FLASH_NCS must be PG12; RAM_NCS on PG6; CARD_DETECT.
   - `+3V3` on the memories, and `+5V0` vs `+5VA`.
   - The USB-C sheet is missing.
9. **Sleep gating.** The REF35300 and CAN sit on 5V5. LDO enables, SD and LED
   load switches, bleeder values, FPWM vs auto-PFM bucks. The blue LEDs draw
   about 370 mA: intended?
10. **Option C.** A PB-switched RF supply that **defaults on**; a PB wake
    timer and a watchdog running in low power; a GNSS backup supply.
11. **Memory and keys.** 8 MB HyperRAM (not 64 MB). There is no free
    internal-flash sector for the recovery secret: use the persistent store
    or HyperFlash parameter sectors. XIP from HyperFlash vs hot code in ITCM
    for TDMA timing.
12. **Debug header.** T_VCC on the 3.0 V reference net, the NRST pin number,
    and the UART names (they are UART5/UART7).

The VREFBUF ban does not apply to this board (Rylan, msg551).

---

## 7. To discuss (open questions, not decisions)

1. Image signatures: Ed25519 now, ML-DSA-44 with the PQ stages?
2. SparkCore: a full HwTest image on request, plus a short self-test on
   every boot?
3. When does a new image confirm itself: after it is heard by a peer?
4. The PA and LNA figures and settle times (hardware question 3)?
5. Should the driver have a local PA self-protection back-off, or leave even
   that to the application?
6. Use Semtech's LR20xx driver under Clear BSD (no patent grant)?
7. Link-control MAC: 8 B, with the key derived from the PQ critical-type key
   material?
8. Mixed RFD900x/LR2021 fleets: documented only for now. Which way later:
   bridge at the GS, fly both RF boards, or replace everything?
9. Post-landing: option B or C (A dropped, msg576)? The locator beacon's
   band, and what signal is easiest to find by hand with a VNA?
10. The battery capacity, and the sleep currents of the MCU, GNSS and
    regulators?
11. Is there an LSE crystal for the RTC in sleep? (Today VBAT is on 3V3D.)
12. Is the AV bay being off CAN in sleep (5V5 off) acceptable?
13. Should a battery-low rule be allowed to lengthen the sleep period?
14. The profile rules (no switch in critical phases unless failing; only
    profiles that meet the safety bounds) and the sleep rules?
15. Home profile LoRa SF7/500, or SF7/812.5 if 500 kHz fails the band's
    bandwidth rule?
16. Recovery-secret storage: the persistent store or HyperFlash parameter
    sectors?
17. One profile for the whole mesh first, per-neighbour profiles later?
18. Option C details: the Power Board's sleep current, its maximum and
    minimum sleep durations, and what the ground may change?
19. Do AB and FC have no link-loss reaction after landing? (VB is already
    pre-launch only.)
20. Step-down details in critical phases: a shorter commit lead, and GFSK
    left out?
21. **Band:** 2.4 GHz ISM (§15.247, encryption allowed) or amateur 13 cm
    (Part 97: licensed control operator, authentication only, no encryption
    on air, so the PQ sealing plan changes)?
22. The external PA's output P_PA, the antennas and ground plane for
    2.3 GHz, and a Wi-Fi survey at the site if ISM is chosen?

---

## Appendix: key numbers

- **LR2021, HF path** (DS = LR20xx datasheet Rev 2.2, July 2026):
  - tunes 1500–2500 MHz (DS Table 3-8, FRRF2/FRRF4); characterised at
    2.45 GHz (DS §3.4);
  - HF PA up to +12 dBm, 23 mA (DS Tables 3-22 and 3-5): the external PA's
    drive level;
  - RX on the HF path 6.4–10.9 mA (DS Table 3-7: LoRa SF7 125–1000 kHz
    6.4–7.5 mA, FLRC 260 kb/s 7.3 mA, 2600 kb/s 10.9 mA); sleep 0.5–1.4 µA;
  - RX↔TX turnaround about 0.1 ms.
- **ABORT wait bound per cycle S:** S + air(248 B), with the example cycles
  S of the detailed revision (10ce6aeb §3.3: N = 3, a root downlink phase,
  a GS phase holding 248 B, an RRLS phase holding 200 B, guards). The
  airtimes are the same on the HF path, so the bounds are too:
  - FLRC 650: 50 ms + 4.3 ms ≈ **54 ms** (50 ms still holds 4.3 + 3.5 ms of
    safety phases + the 28 ms example downlink + guards);
  - LoRa SF7/500: 400 ms + 97.3 ms ≈ **0.5 s** (400 ms holds 97.3 + 79.4 ms
    + the 200 ms example downlink + guards);
  - LoRa SF7/812.5 with the same 400 ms cycle: 400 + 59.9 ≈ 0.46 s; a
    shorter cycle is possible once its downlink allowance is chosen.
- **FC 3 s ground timeout:** a profile needs a cycle ≤ 500 ms so that 5
  consecutive losses are needed. SF7/500: 2500 + 400 + air(40 B) 20.5 ms =
  2920.5 ms < 3000 ms, so 5 losses. SF9/500 (1 s cycle) times out after 2.
- **Post-landing energy per cycle** *(est.)*:
  - location report on the main radio, SF11/500, 40 B (246.8 ms of air):
    bare LR2021 HF PA at +12 dBm, about 5.7 mA·s (23 mA, DS Table 3-5).
    With the external PA, add its current: **PLACEHOLDER** (part not
    chosen). The earlier 7 mA·s was the 915 MHz LF PA at +14 dBm;
  - plus MCU about 26 mA·s, plus GNSS hot fix about 60 mA·s;
  - option C adds about 46 mA·s for the boot and the SD write;
  - a GNSS cold fix (about 900 mA·s) wipes out option C's gain, so C needs a
    GNSS backup supply.
- **Sources:**
  - LR20xx datasheet Rev 2.2: <https://lv.mouser.com/pdfDocs/63293790LR20xxDatasheet_V2_2.pdf>
    (Tables 3-5, 3-7, 3-8, 3-13, 3-18, 3-22, 7-6, 9-3, 18-1; §3.4, §9.1.5,
    §18.3);
  - Semtech USP and its licence: <https://github.com/Lora-net/usp>;
  - 47 CFR 15.247: <https://www.law.cornell.edu/cfr/text/47/15.247>;
  - 47 CFR 97.113: <https://www.law.cornell.edu/cfr/text/47/97.113>;
    47 CFR 97.301 (amateur bands).
