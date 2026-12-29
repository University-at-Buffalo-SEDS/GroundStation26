# LR2021 RF board: radio driver plan

Status: **plan only, for Rylan's approval** (msg549). Revisions 2 and 3
answer the independent review and re-review; the mapping table is at the end. There is no schematic
work and no code here, and nothing is flashed. The hardware is a work in
progress, so every hardware statement below is an assumption to confirm
(section 9).

This plan covers the three new boards: a GS ground node, an RRLS ground node
and the flight node in the rocket. Its generic parts are in
[`radio-link-classes.md`](radio-link-classes.md) and are not repeated here:

- the content-agnostic split (driver = air scheduling + PHY; SEDSnet = order,
  priority, batching, reliability, de-dup, repeats; application = repeat
  policy and stop rules);
- the SEDSnet pull API and link hints;
- framing v2;
- adaptive yield-based turns and their no-deadlock proof;
- meshing;
- the Launch and ABORT change lists.

This plan adds what is specific to the LR2021: bring-up, driver internals,
PHY profiles, protocol selection, the beacon and post-landing sleep, GNSS
time, antenna-fault detection and provisioning.

Sources:

- the Semtech LR20xx datasheet Rev 2.2, 29 Jul 2026 (*DS*; tables are cited
  as "DS T3-x"):
  <https://lv.mouser.com/pdfDocs/63293790LR20xxDatasheet_V2_2.pdf> and the
  copy cited in the workspace report;
- the Semtech product page <https://semtech.com/lr2021>;
- Semtech USP <https://github.com/Lora-net/usp> (licence:
  <https://github.com/Lora-net/usp/blob/master/LICENSE.txt>);
- 47 CFR 15.247 <https://www.law.cornell.edu/cfr/text/47/15.247>;
- `reports/Custom RF frontend mesh design.md` (Part B, LR2021 + STM32H735);
- the PQ design (`sedsnet-pq-crypto` f94f57c, `docs/design/pq-crypto.md`);
- SEDS LaunchCore `origin/main` 125b7db (3.0.0) and SEDS SparkCore
  `origin/main` 1e3fdbe (0.2.1);
- Rylan's block diagrams and WIP schematic (msg545, msg546, msg548).

Values marked *(est.)* are estimates. They are not datasheet values.

---

## 1. Roles and hardware assumptions

### 1.1 Roles (msg546)

| Node | Board | Link node id | Notes |
|---|---|---|---|
| Flight | new RF board in the rocket | 0 (root while flying) | leads each cycle with the beacon; CAN-FD to the AV bay |
| GS ground | new RF board at the station | 1 | USB-C to the GS host; the host runs SEDSnet and the application, and the air driver runs on this board |
| RRLS ground | new RF board at the RRLS | 2 | same as the GS board |
| (legacy) | RFBoard26 + RFD900x, GS RFD modem | separate network | no direct air interop (section 6) |

With the new boards, the air driver moves out of the GS host and into the
ground board's firmware. The host↔board link becomes an ordinary wired
SEDSnet side over USB. The radio side, with the pull API, lives on the board.

### 1.2 Hardware (WIP schematic and the older block diagram; to be confirmed)

- **MCU.** STM32H735: 550 MHz Cortex-M7; 2× OSPI/HyperBus (64 MB HyperFlash
  NOR + 8 MB HyperRAM per the schematic); one DAC with two outputs; 16-bit
  ADCs; REF35300 3.0 V external reference.
- **Radio.** Semtech LR2021: one PLL; LF path 150–960 MHz and HF path
  1.5–2.5 GHz, half-duplex, band selected in software (DS T3-8 FRRF1–4).
- **RF front end.**
  - 3× ADI HMC7992 SP4T switches on GPIOs;
  - an external LNA;
  - a heat-sinked PA;
  - a directional coupler with 2 RF power detectors → low-pass filters →
    H7 ADC (forward and reflected power);
  - SMA-F with an RHCP antenna;
  - about 10–15 control GPIOs in total.
- **Separate beacon chain** (its use depends on the beacon option, section 7). PLL +
  mixer, DSB ASK or SSB/DSB FSK, driven by an H7 DAC IF through a
  single-ended-to-differential buffer, a 4:1 balun and a PA, on its own SMA.
  Configured over SPI.
- **GNSS.** Dual-band, over UART (1.8 V level shifter), plus PPS.
- **Clock.** A 32 MHz clipped-sine TCXO (about 500 ppb), powered from the
  LR2021's TCXO LDO. It feeds the LR2021, the beacon PLL and the H7 HSE.
  **The LR2021 must power the TCXO before the H7 can run on HSE.**
- **Power.**
  - USB-PD plus the SIS line through an ideal diode;
  - FCCM bucks: 12V0 (PA), 5V5 (→ LNA LDO 5V0), 3V7 (→ 3V3D, 3V3A, 1V8 LDOs).
- **Connectors.** USB-C FS, 2× CAN-FD, SD, SIS, GPIO, STDC14 debug,
  BOOT0/NRST, RGB LEDs.

The pin, power and memory details are in the read-only board sketch
`~/sim-scratch/lr2021-board-sketch.md` (it lists 26 hardware questions in its
section 7). It is referenced here, not copied. The facts that change this plan:

- **Closest firmware.** H7-Prototype has the same STM32H735, the same
  IS66WVH64M8DBLL HyperRAM and S26HL512T HyperFlash, direct SMPS, LaunchCore
  A/B verify-at-boot with execute-in-place from HyperFlash. Its pieces are the
  starting point. (H7-Prototype's "never enable VREFBUF" rule stays
  H7-Prototype only and does not apply here, msg551.) This board swaps the OCTOSPI ports (remappable).
- **The PSRAM is 8 MB** (schematic), not the 64 MB in the old diagram.
- **Crypto.** The H735 has **no PKA**. CRYP (AES) and HASH (SHA-256/HMAC)
  speed up symmetric crypto and the image check. ML-DSA/ML-KEM run in
  software: verify about 7 ms, sign about 22 ms at 400 MHz *(est.)*.
- **DAC.** There is one DAC with two outputs (PA4/PA5), and PA4 is already
  USB_FAULT. The 12 V trim and the beacon IF both need a DAC output. The H735
  DAC is about 1 MSPS *(verify)*, not the diagram's "10+ MSPS", so the beacon
  IF may need an external DAC (section 9).
- **Clock.** The TCXO is powered from the LR2021's LDO. The MCU must boot on
  HSI and must fall back to HSI if the TCXO stops. Radio sleep stops the
  clock. **Any beacon-chain TX needs the LR2021 oscillator running.**
- **Power gating.** Only 5V5 and 12V0 can be switched off.
  - Turning 5V5 off also cuts both CAN transceivers and the REF35300.
  - The sleep floor is about 8–15 mA as drawn, and about 1–2 mA with the
    sketch's proposed gating changes *(est.)*.
  - 12V0 (LMR51430) is a buck: the PA rail needs VIN above about 13 V, and must
    be enabled only after the DAC trim is set.
- **Key storage.** Internal flash has no free sector for a recovery-secret
  page pair: the H735 has 128 KB sectors, and H7-Prototype's layout uses all
  eight. See section 8.
- **GNSS UART** can use PA10. SWO is then valid only on PB3.

---

## 2. Bring-up

Stages from power-on to joining SEDSnet. Each stage lists what it checks and
what a failure does. **The rule throughout: any failure that could put RF on
the wrong band, at the wrong power or into a bad antenna blocks TX. Every
other failure degrades the node and is reported.**

### 2.1 Stage 0: power-on and LaunchCore

- **LaunchCore 3.0.0** (GPLv2) runs from internal flash. It validates A/B
  slots in external storage (the `stm32h7_external_basic` template and the
  `stm32h7_extflash_example` board, with HyperBus/XIP drivers). It checks the
  image header, CRC32 and SHA-256, then the **Ed25519** signature on images and
  provisioning records. It uses redundant sequence-numbered metadata,
  pending-boot with rollback, persistent K/V storage and a boot-info hand-off
  block (LaunchCore `README.md`, `docs/security_model.md`,
  `docs/provisioning.md`).
- **Signatures.** The PQ design (section 15.5) moves image signatures to
  ML-DSA-44 under an offline release key, with verification at activation
  (8.4 ms on a G4). For this board: **Ed25519 now; ML-DSA-44 when the PQ
  stages land** (open question 1).
- **Slot selection and fallback.**
  - A pending image boots once. It must mark itself confirmed, and does so
    after stage 3 succeeds.
  - Otherwise LaunchCore rolls back to the confirmed slot.
  - If no slot is valid, the board stays in LaunchCore recovery (LCRP over
    USB/UART).
  - **TX is impossible in LaunchCore**: it never touches the LR2021, the PA
    rails or the beacon PLL.
- **Before LaunchCore runs**, the PA (12V0) and LNA (5V0) enables have
  hardware pull-downs, so they default off *(confirm on the schematic)*.

### 2.2 Stage 1: board checks (SparkCore)

SparkCore 0.2.1 is the bring-up test framework:

- `board.json` manifest; a runner that survives hung tests through the
  watchdog;
- the plain-text result protocol over SWD/UART;
- bus sweeps from slowest to fastest; test modules;
- a safety rule: never write option bytes, and run the H7 at 550 MHz only if
  CPUFREQ_BOOST is already set.

Board ports live in the board repository (for example `H7-Prototype/HwTest`).
Two uses:

- **(a) Bench HwTest image.** A separate SparkCore image, the full manifest,
  run at the bench before first use and after any hardware change.
  LaunchCore boots it on request: a K/V boot flag set from the host tool, or
  BOOT0 at the bench (open question 2).
- **(b) Power-on self-test (POST) in the main image.** A fast subset using the
  same board test functions linked into the main image, run before the radio
  starts. It reports through SEDSnet once SEDSnet is up, and is held in RAM
  until then.

| Check | Bench (a) | POST (b) | On failure |
|---|---|---|---|
| Clocks: H7 on HSI; LR2021 up on HSI-clocked SPI; TCXO enabled by the LR2021 (SetTcxoMode); HSE ready and within tolerance against HSI/LSE | yes | yes | no HSE: stay on HSI, **block TX** (radio timing invalid), report `CLOCK_FAULT` |
| HyperRAM / HyperFlash: march + bus-line tests (SparkCore modules) | full | quick pattern on a scratch area | flash fault: no OTA slot writes; PSRAM fault: degrade (smaller buffers); report |
| SD card | yes | presence + read | degrade (no local log); report |
| CAN-FD ×2: transceiver echo / loop-back | yes | loop-back mode | one bus down: degrade, report; both down on the flight node: report over the radio |
| USB-PD contract, SIS input | yes | read status | report |
| Rails and monitors: 12V0, 5V5/5V0, 3V7, 3V3D/3V3A, 1V8 within limits (ADC) | yes | yes, with PA and LNA rails **off** then briefly on, unloaded | rail out of range: **block TX** if 12V0 or 5V0; otherwise degrade |
| LR2021 present: BUSY toggles, IRQ line, GetVersion; LF and HF calibration | yes | yes | absent or bad version: **block TX**, radio down, report |
| RF switches: each HMC7992 state read back if the hardware allows, otherwise drive the known RX state and check the detectors stay at no-power | yes | drive the RX state | **block TX** |
| PA off: forward and reflected detectors read their no-power floor with the PA disabled | yes | yes | detector above floor with the PA off (leak or bad detector): **block TX** |
| Beacon PLL lock (SPI config, lock detect) with its PA off | yes | yes | beacon TX unavailable; main radio unaffected; report |
| GNSS: UART traffic, PPS edges within 1 s ± tolerance | yes | traffic only (a fix can take minutes) | degrade: time from SEDSnet only; recovery position unavailable; report |
| Antenna: low-power TX into the antenna with the coupler; return loss above threshold | yes (bench, into a load and the antenna) | **no** (POST never transmits) | – |

POST takes about 100–300 ms *(est.)*. It never transmits.

### 2.3 Stage 2: main image and radio driver start

Init order:

1. **Clocks.** HSI → LR2021 reset → LR2021 TCXO supply on → H7 to HSE
   (2.2 check).
2. **Front-end safe state.**
   - PA disabled, PA rail (12V0) off (it is enabled only after the DAC trim
     is set, per the sketch);
   - LNA rail on only when RX is needed;
   - all HMC7992s in the RX path of the default band;
   - beacon PA off.
3. **LR2021.** Set the regulator mode (DC-DC), calibrate both bands, set
   packet type and modulation to the **home profile** (section 4), and set the
   standby mode to STDBY_XOSC so turnarounds are fast.
4. **Load the provisioned radio configuration** (section 8). If it is missing
   or invalid, the radio stays RX-only and reports `UNPROVISIONED`. **No TX
   without a valid regional limit table.**
5. **Start SEDSnet**: router, pull side for the radio, time sync with the
   GNSS PPS source if present.
6. **Driver to Idle-RX on the home profile.** Listen for one full cycle of the
   home profile before transmitting anything. Join through the join phase
   (radio-link-classes 5.5).
7. **Confirm the pending image** to LaunchCore once 1–6 succeed and the node
   has been heard by a peer, or after 60 s of clean RX with no peer (open
   question 3).

---

## 3. Driver internals

### 3.1 State machine

```
            +-------+   POST ok, config ok    +-----------+
 reset ---> | INIT  | ----------------------> |  IDLE-RX  | <------------------+
            +-------+                         +-----------+                    |
               | POST/config fail                 |   ^   \                    |
               v                                  |   |    \ my phase / tail   |
            +-------+                             |   |     v                  |
            | FAULT | <---- detector/rail/PLL ----+   |   +------+  E/deadline |
            +-------+       fault in any state        |   |  TX  | ------------+
               |  ^                                   |   +------+
   operator    |  | fault persists                    |
   reset /     v  |                         commit at boundary
   fault clear +--+                                   |
                                                +-----------+  lost contact
                                                | P-SWITCH  | ---> revert ---> HOME
                                                +-----------+
   app sleep command (authenticated, phase allows)
   IDLE-RX ---------------------------------> SLEEP (duty cycle) --- wake ---> IDLE-RX
```

- **INIT.** Section 2.
- **IDLE-RX.** RX on the current profile. RX stamps come from the LR2021's
  hardware timestamps, 31.25 ns ticks (report B1, DS §5.5).
- **TX.** The node's phase or the tail. Each TX uses the front-end sequence in
  3.4, pulls frames (radio-link-classes 4.2) and sets E on its last frame.
- **P-SWITCH.** The profile-change handshake (section 5.3).
- **SLEEP.** The post-landing duty cycle (section 7).
- **FAULT.**
  - PA and beacon PA off, switches to RX.
  - RX may continue if the fault is TX-side only.
  - The fault code is reported over SEDSnet through a generic RF-health type
    the application declares.
  - The driver never decides an application reaction.

### 3.2 Scheduler

It is the generic adaptive scheduler (radio-link-classes 5.3–5.5), with LR2021
timing:

- **Guards.** About 0.4 ms per handover (report B4): 100 µs propagation at
  30 km + RX→TX 107 µs (DS T3-23) + clock error with GNSS-disciplined time.
  Add the front-end settle (3.4).
- **Slot timing.** An MCU timer compare drives a DIO, and the LR2021 starts TX
  in hardware on the edge (DS §6.3.9, report B1).
- **Phase plan per profile.** Computed with the `mac_policy::plan` structure
  generalised to N phases. Inputs: each profile's airtime function, its MTU
  (255 B; the FIFO is 256 B, extendable to 1 KB, report B1) and turnaround
  times.
- **Cycle structure** (radio-link-classes 5.3, rules Y1/Y2):
  - the root phase;
  - one fixed **safety reservation** per listed ground node, sized for its
    safety budget plus guards: 2–11 ms on FLRC;
  - then an **adaptive data region**.
- **Data region.** Owners hand over by E or YIELD (about 10 B, 0.2 ms on
  FLRC 650). Leftover time goes round-robin to nodes that reported backlog,
  subject to the skipping rules in radio-link-classes 5.5.
- **Safety frames never use the data region.** They wait for their node's
  next reservation, so W_abort ≤ S + air(P) holds whatever the data region
  does.
- **Mesh size.** **N ≤ 8 nodes on FLRC profiles; N = 3 on LoRa SF ≥ 9**, where
  a phase holding a safety frame costs hundreds of ms (table in 4.2).
- **Packing.** Several SEDSnet frames per LR2021 packet, up to the MTU, each
  with its 4 B framing-v2 header *(the multi-frame sub-format is open,
  radio-link-classes open question 9)*.

### 3.3 Worst-case bounds

**Abort wait.** A safety frame queued at a ground node waits at most one
cycle S for its phase, then its own airtime. The bound is
**W_abort ≤ S + air(P_safety)**, with P = 248 B (radio-link-classes 5.1).

**Example cycle S per profile**, chosen for N = 3:

- one root downlink phase D;
- a GS phase holding 248 B;
- an RRLS phase holding 200 B;
- guards.

| Profile | air(248) | air(200) | D (example) | S (rounded) | W_abort bound |
|---|---|---|---|---|---|
| FLRC 1300 CR3/4 | 2.1 ms | 1.7 ms | 28 ms | 50 ms | 52 ms |
| FLRC 650 CR3/4 | 4.2 ms | 3.4 ms | 28 ms | 50 ms | 54 ms |
| FLRC 260 CR3/4 | 10.5 ms | 8.6 ms | 60 ms | 100 ms | 111 ms |
| GFSK 100 kb/s | 20.7 ms | 16.9 ms | 170 ms | 250 ms | 271 ms |
| LoRa SF7/500 | 97.3 ms | 79.4 ms | 200 ms | 400 ms | 497 ms |
| LoRa SF9/500 | 307 ms | 251 ms | 313 ms | 1000 ms | 1307 ms |
| LoRa SF11/500 | 1025 ms | 841 ms | 1046 ms | 3000 ms | 4025 ms |
| LoRa SF12/500 | 1886 ms | 1559 ms | 1927 ms | 6000 ms | 7886 ms |

Airtimes are worked out in 4.2. The D column is an example downlink
allowance, not a requirement.

**HEARTBEAT vs the FC's 3 s timeout** (review H6). HEARTBEAT is IMMEDIATE +
`latest_value`, sent every 500 ms.

- **If S + air(heartbeat) ≤ 500 ms**, every heartbeat gets its own phase.
  - After m losses, the receive gap is ≤ (m + 1)·500 + S + air.
  - A timeout then needs m ≥ 5.
- **If S > 500 ms**, a newer heartbeat replaces the older one in the queue.
  - The effective cadence is S, and the gap is ≤ (m + 1)·S.
  - A timeout needs only m ≥ ⌈3000/S⌉ − 1 losses.

| Profile | S | air(40 B) *(est.)* | losses needed for a 3 s timeout |
|---|---|---|---|
| FLRC 1300 / 650 | 50 ms | < 1 ms | 5 |
| FLRC 260 | 100 ms | about 2 ms | 5 |
| GFSK 100k | 250 ms | about 4 ms | 5 |
| LoRa SF7/500 | 400 ms | about 22 ms | 5 (2500 + 422 = 2922 < 3000) |
| LoRa SF9/500 | 1000 ms | about 72 ms | **2** (3 × 1000 = 3000) |
| LoRa SF11/500, SF12/500 | ≥ 3000 ms | – | **0–1** |

So:

- **SF9/500 does not meet P2** (5.4). Revision 1 made it the home profile and
  said "m ≥ 4", which was wrong.
- **The home profile is now S3 (LoRa SF7/500).**
- SF9/500 is a failing-link step only.
- SF11 and SF12 are recovery-only.

### 3.4 Front end: band paths, sequencing and timings

Path selection: LF (sub-GHz) or HF (2.4 GHz), TX or RX, PA or bypass, LNA or
bypass. That is a set of HMC7992 states plus PA and LNA enables, made part of
each **profile** (band) and each **TX/RX transition**.

**TX sequence:**

1. LR2021 in STDBY_XOSC/FS.
2. Switches to the TX path of the profile's band.
3. Wait t_sw, the HMC7992 switching time *(est. < 1 µs; confirm from the ADI
   datasheet)*.
4. PA rail already up during a TX phase; PA enable.
5. Wait t_pa, the PA bias settle *(est. 1–10 µs; unknown, open question 4)*.
6. LR2021 TX: STDBY_XOSC → TX 76 µs (DS T3-23).
7. At TX done: PA disable → switches to RX → LR2021 TX→RX 91 µs (DS T3-23).

**RX↔TX turnaround** = 107 µs (DS) + t_sw + t_pa. Budgeted at **0.15 ms**
*(est.)* inside the 0.4 ms guard.

**Rules:**

- **The PA is never enabled unless** the switch path is TX for the same band,
  the reflected-power check passed on the last TX (3.5), and the regional
  limit allows the profile's power.
- **A band change** (LF↔HF) happens only in standby with the PA off. It needs
  a recalibration if not cached, plus the PLL lock (32 µs, DS T3-23).
- **The PA rail (12V0)** is switched off outside TX phases only in SLEEP. In
  flight it stays up so TX phases need no rail start-up.

### 3.5 Forward and reflected power (antenna faults)

- **Sampling.** The coupler detectors are sampled by the H7 ADC, through the
  LPFs and against the REF35 reference, during every TX longer than the
  detector settle time *(est. tens of µs)*. Forward and reflected readings are
  converted to dBm through a per-board calibration table (provisioned,
  section 8). Return loss RL = P_fwd − P_ref; VSWR is derived from it.
- **What the driver reports upward.** Per TX phase: P_fwd, P_ref, RL, and a
  status of OK / DEGRADED (RL below a provisioned warn threshold, *(est.)*
  10 dB) / FAULT (RL below *(est.)* 6 dB, or P_fwd low with the PA enabled).
  These go into a generic RF-health telemetry type the application declares.
- **The reaction is the application's** (for example, warn the operator, or
  switch the antenna or route).
- **One local exception, for Rylan to confirm (open question 5).** PA
  self-protection: if reflected power exceeds the PA's damage limit on 3
  consecutive TX phases, the driver backs the power off by 6 dB and reports
  `PA_PROTECT`. This is hardware protection, not link policy.

---

## 4. PHY profiles on the LR2021

### 4.1 Modems (DS §1.1, T3-8)

| Modem | Range on the LR2021 | Use here |
|---|---|---|
| FLRC | 0.13–2.6 Mb/s (≤ 1.3 Mb/s below 470 MHz), CR 1/2, 2/3, 3/4 + interleaving | high-rate steps |
| (G)FSK / MSK | 0.5–2000 kb/s (433 MHz–2.5 GHz) | mid-rate; needs hopping in US 915 when narrow (4.3) |
| LoRa | SF5–SF12, BW 7.8–1000 kHz (≤ 500 kHz below 434 MHz) | range steps, the home profile and the beacon/recovery profile |
| BPSK | 0.1–0.6 kb/s, **TX only** (DS T3-8 "Bit rate, BPSK … Tx only") | **not a link profile**: one LR2021 cannot receive another's BPSK; usable only toward a receiver that can (an SDR), so excluded |
| OOK, O-QPSK, BLE, Wi-SUN, LR-FHSS | various | not used |

**Bands and power.**

- LF path 150–960 MHz: up to **+22 dBm** (105 mA at 868/915 MHz; 72 mA at
  +20 dBm; 27 mA at +14 dBm; DS T3-5).
- HF path 1.5–2.5 GHz: up to **+12 dBm** (23 mA; DS T3-5).
- The board's external PA can go higher. Its gain and current are open
  question 4.

**RX current** (DS T3-6, LF): LoRa SF7 125–500 kHz 5.7–5.9 mA; FSK 5.5–5.9 mA;
FLRC 260 kb/s 6.6 mA, 2600 kb/s 10.4 mA. Boosted LNA adds 1.2 mA.

**Sleep current** (DS T3-4): 0.47 µA (no retention, no RTC) to 1.4 µA (data
retention + RTC). STDBY_RC 1.21 mA; STDBY_XOSC 1.79 mA.

### 4.2 The ladder (sub-GHz, 915 MHz)

Sensitivities are from DS T3-12 (FLRC 1 % PER), T3-14 (FSK 0.1 % BER) and
T3-17 (LoRa, 64 B payload).

Airtimes are by hand:

- **LoRa** uses Semtech's formula: T_sym = 2^SF/BW; preamble 8 + 4.25
  symbols; payload symbols = 8 + max(⌈(8·PL − 4·SF + 28 + 16·CRC −
  20·IH)/(4·(SF − 2·DE))⌉·(CR + 4), 0); explicit header, CRC on, CR 4/5;
  low-data-rate optimisation off (T_sym < 16 ms).
- **FLRC** = PL·8 / net rate + (16 b preamble + 32 b sync + 16 b header +
  32 b CRC) / raw rate *(overhead est.)*.
- **FSK** = (PL + 11 B overhead) · 8 / rate *(overhead est.)*.

| Step | Profile | Net rate | Sensitivity | 64 B air | 255 B air (max MTU) | US 915 status |
|---|---|---|---|---|---|---|
| S0 | FLRC 1300 kb/s CR 3/4 | 975 kb/s | −104.5 dBm | 0.60 ms | 2.17 ms | DTS if 6 dB BW ≥ 500 kHz *(expected; measure)* |
| S1 | FLRC 650 kb/s CR 3/4 | 487 kb/s | −107 dBm | 1.20 ms | 4.33 ms | DTS *(expected; measure, report B2)* |
| S2 | FLRC 260 kb/s CR 3/4 | 195 kb/s | −111 dBm | 2.99 ms | 10.83 ms | likely < 500 kHz → hopping *(est.)* |
| S2b | GFSK 100 kb/s (dev 50 kHz) | 100 kb/s | −110.5 dBm | 6.00 ms | 21.28 ms | narrowband → hopping (optional step) |
| S3 | LoRa SF7 / 500 kHz | 5.47 kb/s | −122 dBm | 29.5 ms | 99.9 ms | DTS *(expected; measure the 6 dB BW)*; **home profile** |
| S4 | LoRa SF9 / 500 kHz | 1.76 kb/s | −127.5 dBm | 97.5 ms | 312.6 ms | DTS *(measure)*; failing link only (fails P2) |
| S5 | LoRa SF11 / 500 kHz | 0.54 kb/s | −133 dBm | 328.7 ms | 1045.5 ms | DTS *(measure)*; recovery only |
| S6 | LoRa SF12 / 500 kHz | 0.29 kb/s | −135.5 dBm | 616.5 ms | 1927.2 ms | DTS *(measure)*; recovery/beacon only |
| – | LoRa SF10 / 125 kHz | | −136 dBm | 698.4 ms | 2295.8 ms | **not allowed** for 64 B in US 915: narrowband dwell ≤ 0.4 s per channel |
| – | LoRa SF12 / 125 kHz | | −141.5 dBm | 2793 ms | 9019 ms | not allowed (same) |

**Link margin examples** (report B2: 30 km, 0 dBi rocket antenna, 10 dBi
ground Yagi, 2 dB cable). Bare LR2021 at +22 dBm receives −91 dBm:

| Step | Margin |
|---|---|
| S1 (FLRC 650) | 16 dB |
| S2 (FLRC 260) | 20 dB |
| S3 (SF7/500) | 31 dB |
| S4 (SF9/500) | 36.5 dB |

A +30 dBm front end adds 8 dB.

**Switch timing bounds the switch rate.** A packet-type change needs
standby + SetPacketType + modulation and packet parameters over SPI
(16 MHz, DS §3.7) *(est. 0.2–0.5 ms)*, plus the PLL lock (32 µs), plus any
band recalibration. That is negligible against the coordination: a switch
takes effect at a cycle boundary agreed at least 4 cycles ahead (5.3). At S3
that is ≥ 1.6 s; at S1, ≥ 200 ms.

### 4.3 Regulatory limits that matter (US; Part 15)

**902–928 MHz, 15.247:**

- **Digital modulation (DTS)**: 6 dB BW ≥ 500 kHz. Limits: **1 W conducted**,
  PSD ≤ 8 dBm per 3 kHz, no hopping.
  - Whether LoRa at a 500 kHz setting qualifies depends on its measured 6 dB
    bandwidth, which sits close to the limit. **Every "DTS" mark in 4.2 must
    be measured** before it is relied on. If it fails, those steps fall under
    the hopping rules.
  - LoRa at BW 500 kHz: 8 + 10·log₁₀(500/3) ≈ 30.2 dBm, so the PSD limit is
    not binding.
- **Otherwise frequency hopping**, one of two cases:
  - **≥ 50 channels**: dwell ≤ 0.4 s per 20 s, 1 W.
  - **≥ 25 channels, if the 20 dB BW ≥ 250 kHz**: dwell ≤ 0.4 s per 10 s,
    **0.25 W**.
- **Antenna gain** above 6 dBi reduces the conducted limit dB for dB. A
  10 dBi ground Yagi on a DTS profile → ≤ 26 dBm conducted.
- **Hopping per cycle** for narrowband steps: at a 50 ms cycle, each channel
  of 50 gets 8 × 50 ms = 400 ms per 20 s, exactly at the limit. **Use ≥ 64
  channels, or hop twice per cycle** (report B2).

**2.4 GHz** (2400–2483.5 MHz, 15.247). Same DTS/FHSS structure. The LR2021 HF
PA gives only +12 dBm, which leaves −1 dB margin at 30 km for FLRC 260
(report B2). **2.4 GHz is for a ground↔ground backhaul only.**

**Part 97 (amateur) is not used.** It forbids messages encoded to obscure
their meaning, which conflicts with SEDSnet sealing (report B2).

**Enforcement.** The provisioned regional table (section 8) lists allowed
bands, channels, maximum conducted power and antenna gain. The driver refuses
any profile or power outside it.

### 4.4 Driver source and licence

- **Use Semtech's official driver.** The LR20xx driver is in **Semtech USP**
  (Unified Software Platform), at
  `smtc_rac_lib/smtc_radio_interface/radio_drivers/lr20xx_driver` (LR20XX
  driver v2.1.0 per the USP release notes; USP v1.3.0). It is under **The
  Clear BSD License** (Semtech, 2025): keep the notice; no endorsement; **no
  patent licence is granted**.
- **Compatibility.** Clear BSD is a permissive licence and is GPL-compatible,
  so it fits our GPLv2 repositories (LaunchCore, SparkCore and SEDSnet are
  GPLv2) and embedded binaries. The notice must be reproduced with
  binaries.
- **Patents.** The missing patent grant is a residual risk (LoRa patents are
  Semtech's own; using their chip with their driver is the intended use).
  Open question 6.
- **No hand-written register map.** Only the HAL glue (SPI, BUSY, IRQ/DIO,
  reset, TCXO control, timers) is ours.
- **For host simulations and tools**, the third-party Rust `lr2021` crate
  (no_std, async; MIT per its README badge, not verified from its LICENSE
  file; partial, v0.14) could be used. It is not used for firmware.

---

## 5. Protocol selection

### 5.1 Inputs, both directions

- **Per received packet** (DS §9.9.9, §11.3.8, §18.4.4): RSSI, LoRa SNR in
  ¼ dB, FLRC RSSI at sync, FSK LQI, frequency offset. Also the CRC-error and
  header-error counters.
- **Loss.** From missed beacon sequence numbers (the ETX metric,
  `mac_policy::LinkMetric`) and missed expected phases.
- **The other direction.** Each node puts a 1-byte "margin as I hear you"
  field in its link-control frames (beacon, YIELD, JOIN). So each end knows
  both directions: margin = RSSI − sensitivity(step), EWMA over about 2 s.
- **Decision metric.** M = min(margin up, margin down) over the neighbours that
  matter (the root decides for the mesh), together with loss.

### 5.2 Ladder rule and hysteresis (one mesh-wide profile in v1)

- **Step down at once** (next commit) when either holds:
  - M < 6 dB for 1 s;
  - loss > 20 % over 2 s.
- **Step down two steps** when no frame arrives from a needed neighbour for
  3 cycles.
- **Step up one step** only when M > 12 dB **at the target step** (the current
  margin minus the sensitivity difference) and loss < 2 %, sustained for 10 s.
  At most one step up per 10 s.
- **Hysteresis.** 6 dB between the down and up thresholds, plus the 10 s
  dwell.
- **The allowed set is filtered by the application's declared bounds** (5.4).

**What GNSS adds.**

- Range r from both nodes' positions: the flight node's position is in its
  telemetry; the ground knows its own.
- Range rate ṙ from velocity.
- Predicted free-space loss FSPL(r) = 20·log₁₀(4πr/λ) at 915 MHz (105.7 dB at
  5 km, 117.7 dB at 20 km, report B2).
- The root **predicts** M 5 s ahead, M(t + 5) ≈ M − 20·log₁₀((r + 5·ṙ)/r),
  and steps down early during fast ascent. It does not wait for loss. GNSS
  only speeds up step-downs; step-ups still need measured margin.
- The antenna-null budget (10–15 dB for roll, report B2) is the reason for the
  6 dB down threshold plus the prediction.

### 5.3 Coordinated, authenticated switching with fallback

1. **PROPOSE.** The root (it hears everyone) sends a link-own frame:
   `{profile id, switch cycle seq = now + k (k ≥ 4), table version, nonce,
   MAC-8}`.
2. **ACK.** Each listed node answers in its phase: `{nonce, MAC-8}`.
3. **COMMIT.** Once every listed node has ACKed, the root sets the beacon's
   "commit pending" flag and repeats COMMIT in every beacon until the switch
   cycle. A node that missed every COMMIT does not switch.
4. **Switch at the cycle boundary.** Both ends reprogram in the guard before
   the boundary (≤ 0.5 ms *(est.)*).
5. **Fallback, straight to home** (review H5, M7). There is no "previous
   profile" step.
   - **A ground node** that hears no frame from the root for **T_lost =
     max(3 cycles of its current profile, 300 ms)** goes to the **home
     profile** (S3, provisioned) and listens there.
     - This covers a node that missed every COMMIT and stayed on the old
       profile: it hears no root, and goes home.
   - **The root** goes to home when any node it listed before the switch is
     silent for T_lost on the new profile.
     - In critical phases, the root also goes home whenever any listed node
       is silent for T_lost, switch or not.
     - So the root never keeps running a profile that a listed node (which
       may be the GS) cannot follow.
   - Once on home, the root announces the switch back in its beacon, and the
     nodes rejoin.
   - **Worst convergence** = max(T_lost on the old profile, T_lost on the new
     profile) + one home cycle (400 ms).
     - Between S0, S1 and S2: 300 + 400 = 0.7 s.
     - S2 → S3 (home): the stranded node on S2 goes home after 300 ms, and
       the root is already home, so 0.7 s.
     - S2b (GFSK, 250 ms cycles) → S3: 750 + 400 = 1.15 s.
     - **S3 → S4 (failing-link step): T_lost on S4 is 3 s, so convergence is
       about 3.4 s.** That is longer than the FC's 3 s (re-review M7).
   - **Against the liveness timeouts, counting the whole outage.** The
     heartbeat gap is not just the stranding. It is:
     - the silence before the step-down is decided (up to 3 cycles);
     - plus the commit lead (k cycles);
     - plus the convergence;
     - plus the heartbeat spacing (500 ms) and one cycle S.

     Worst case, the link dead from the first lost frame:

     | Step-down | k = 4 (as in step 1) | k = 2 (proposed for failing-link step-downs in critical phases) |
     |---|---|---|
     | S0/S1 → next (S = 50 ms) | 150 + 200 + 700 + 500 + 50 = 1.6 s | 1.5 s |
     | S2 → S3 (S = 100 ms) | 300 + 400 + 700 + 500 + 100 = 2.0 s | 1.8 s |
     | S2b → S3 (S = 250 ms) | 750 + 1000 + 1150 + 500 + 250 = 3.65 s | 3.15 s |
     | S3 → S4 (S = 400 ms) | 1200 + 1600 + 3400 + 500 + 1000 ≈ 7.7 s | ≈ 6.9 s |

     So:
     - with k = 2, step-downs among S0, S1, S2 and into S3 stay under the
       FC's 3 s and the AB/VB 5 s;
     - **S2b is removed from the critical set** (it cannot meet 3 s either
       way);
     - **S3 → S4 exceeds both by construction.** It is the home profile
       failing. The FC's ground timeout and the application's link-loss rules
       then apply, and S4 is a last-ditch step that reports
       `SAFETY_BOUND_EXCEEDED`.
   - **Switches only happen on a failing link in critical phases** (P1), so
     stranding is itself a failing-link event.
   - If home also fails, every node stays on home, and the application's
     link-loss rules apply.
6. **Authentication.**
   - PROPOSE, ACK, COMMIT, JOIN and the sleep/wake commands (section 7) carry
     a truncated MAC: 8 B (64-bit; open question 7).
   - The key is a link-control key from the PQ design. Proposal: derived from
     the critical-type MAC key material (PQ 14.3, write-once, available even
     after a lineage loss) rather than the group lineage, so that switching and
     waking never depend on group-key state.
   - Replay protection is the nonce plus the cycle sequence.
   - A forged PROPOSE without the key is ignored.
   - Jamming is outside any MAC's reach. The fallback timeouts are its only
     defence, and they always land on home.

### 5.4 Safety rules for profile choice (for Rylan to confirm)

- **Application-declared critical phases.** The application declares, through
  SEDSnet (a generic "link constraint" record), two things:
  - `critical: bool`;
  - `max_safety_latency_ms`, the W_abort bound required (for example 1500 ms
    from fill to Landed);
  - and `liveness_timeout_ms` (for example 3000 ms, the FC's ground timeout).

  The driver never knows flight states. It only receives these numbers.
- **Rule P1.** While `critical` is set, **no profile switch** unless the link
  is failing. Failing means: loss > 20 % over 2 s, or no frame from a needed
  neighbour for 3 cycles.
- **Rule P2.** At all times, only steps whose W_abort bound (3.3) ≤
  `max_safety_latency_ms`, and whose (m = 4) liveness bound fits
  `liveness_timeout_ms`, are allowed. A failing link may go below that set,
  because the bound is already lost, and the driver reports
  `SAFETY_BOUND_EXCEEDED` upward.
- **Rule P3.** In the PQ design's critical window (fill to reset), profile
  PROPOSEs are allowed only by P1's failing-link exception.
- With the example numbers, the critical set is **S0, S1, S2 and S3** (S2b,
  GFSK, is excluded by the stranding analysis in 5.3). S3 is home, with
  a W_abort bound of 497 ms and 5 losses for the 3 s liveness timeout.
  - S4 is allowed only on a failing link, with `SAFETY_BOUND_EXCEEDED`
    reported.
  - S5 and S6 are recovery-only.

### 5.5 Mixed profiles in the mesh

- **v1 (recommended): one mesh-wide profile.** All three nodes switch
  together. This is simple, needs no per-neighbour state, and the beacon and
  safety frames always reach everyone.
- **v2 (later): per-neighbour unicast profiles.** For example GS↔flight on
  FLRC and RRLS↔flight on LoRa. The cost of a per-packet switch is about
  0.5 ms *(est.)*. Beacons, YIELDs, JOINs and Safety-class frames always use
  the **common** profile (the most robust any neighbour needs). The phase
  plan sizes each phase for its neighbour's profile.

---

## 6. Interop with today's RFD900x boards

**Finding: direct air interop is not feasible.**

- The RFD900x2 runs RFDesign's ASYNC 4.03 firmware, which is closed (SiK
  lineage, but the x2 firmware is not open).
- It hops over 902–928 MHz with a sequence derived from its NETID, using its
  own framing, whitening and ECC/Golay. None of that is published for ASYNC.
- The LR2021's FSK modem could emit GFSK at 64 kb/s, but it would have to
  reproduce the hopping sequence and timing, the sync, the whitening and the
  ECC bit for bit. That is not practical, and not supportable across RFD
  firmware updates.

**Options for Rylan** (open question 8):

- **(A) Bridge at the GS.** The GS host keeps its RFD900x modem (today's
  driver, radio-link-classes) and adds the new GS ground board. These are two
  SEDSnet sides, and SEDSnet routes between them. The rocket flies either
  board.
- **(B) Transition flights carry both RF boards on CAN.** The old RFBoard26
  with its RFD900x and the new flight board, with ground stations for both.
  SEDSnet multipath gives two independent links, which is real diversity.
  This is the recommended first step.
- **(C) Full replacement.** The three new boards replace every RFD900x. The
  RFD900x stays as a spare, separate network.

In every option the two radio networks never share air. The 915 MHz band is
shared, so the RFD's hopping and the LR2021 DTS channels can collide
occasionally. Choose LR2021 channels and power with that in mind, and measure.

---

## 7. Beacon, sleep and recovery: options for Rylan

**The beacon direction is undecided** (msg551, superseding msg550). This
section gives three options, not a decision. All three share the safety rules
in 7.5 and the per-cycle building blocks in 7.1.

### 7.1 Building blocks (estimates unless cited)

| Item | Value | Source |
|---|---|---|
| LR2021 RX | 5.9 mA (LoRa 500 kHz); FSK 5.5–5.9 mA | DS T3-6 |
| LR2021 TX +14 dBm / +22 dBm (915 MHz) | 27 mA / 105 mA | DS T3-5 |
| LR2021 sleep (retention + RTC) | 1.4 µA | DS T3-4 |
| LR2021 sleep → standby, warm / cold | 1 ms / 6 ms | DS T3-23 |
| 40 B LoRa SF11/500 frame | 246.8 ms of air (by hand, 4.2) | |
| 40 B at +14 dBm | 246.8 ms × 27 mA = **6.66 mA·s** | |
| 0.3 s RX window | 0.3 × 5.9 = **1.77 mA·s** | |
| H7 + regulators awake for one wake (about 0.65 s at about 40 mA) | **26 mA·s** *(est.)* | |
| GNSS hot fix (about 2 s at about 30 mA) | **60 mA·s** *(est.; part not chosen)* | |
| GNSS cold fix (about 30 s at about 30 mA) | **900 mA·s** *(est.)* | |
| Board floor while the RF board sleeps but stays powered | **8–15 mA as drawn, 1–2 mA with the sketch's gating changes** | board sketch §3 |
| Normal boot (C) + SD record | about 1 s at about 40 mA + 0.1 s at about 60 mA = **46 mA·s** *(est.)* | below |

A **wake with a position** costs E_wake ≈ 6.66 + 1.77 + 26 + 60 =
**94.4 mA·s**, or 34.4 mA·s if it reuses the last fix.

**Battery assumption:** 1000 mAh, used only as an example (open question 10).
Life scales linearly with capacity. "Life" below is hours after landing until
the battery is empty.

### 7.2 The three options

**Option A: the ground transmits, the rocket listens.**

- **Ground boards.** They transmit a beacon every T_g on a beacon profile.
  - It can come from the separate beacon chain (DAC IF → buffer → PLL/mixer →
    balun → PA). That needs the LR2021 oscillator running (the TCXO feeds the
    beacon PLL), and possibly an external DAC (section 1.2).
  - Or it can come from the ground LR2021 on a LoRa or FSK profile.
- **Rocket.** It listens in windows W_l every T_l, and sends a location frame
  every T_r (60 s in the table).
  - T_g must be shorter than W_l minus one frame, so every window catches a
    beacon.
  - **Receive path R1:** the LR2021's hardware RX duty-cycle mode, if the
    beacon's modulation is LoRa, FSK or OOK on 150–960 MHz. The H7 sleeps
    until a DIO wakes it.
  - **Receive path R2:** the beacon chain populated as a receiver (mixer → IF →
    H7 ADC). Needed only if the band or modulation is outside what the LR2021
    can receive. The H7 is then awake for every window.
- **Flight beacon chain:** not needed with R1; needed as a receiver with R2.
- **Average current.** 5.9·W_l/T_l + E_wake/T_r. The board stays powered, so
  the floor adds on top.

**Option B: AirTag style.** The rocket sleeps → wakes → sends a short beacon
(ID and position) → keeps a short RX window for a ground reply or command →
sleeps again. The ground listens all the time and answers inside the window.

- **Rocket.** It uses only the LR2021 (LoRa SF11/500 on 915 MHz, or the band
  chosen).
  - The RX window opens a fixed delay after its own TX (LoRaWAN Class A
    style), so HSI drift does not widen it.
  - **The flight beacon chain is not needed**, unless Rylan also wants a
    direction-finding carrier (7.4).
- **Ground.** Continuous LR2021 RX. A ground board is mains- or vehicle-powered,
  so power is no concern there. The ground beacon chain is not used.
- **Average current.** E_wake/T_b, plus the floor.

**Option C: like B, but the Power Board (PB) cuts the RF board's power
between wake-ups.** The PB holds the wake timer. The RF board remembers where
it was (msg552).

- **Cycle.**
  1. The PB powers the RF board when its timer expires.
  2. The board boots normally: full LaunchCore verification and the normal
     POST. No special fast-boot path.
  3. It reads its persisted state (below) and sees that it is in recovery
     sleep, with cycle n and its schedule.
  4. It does its job: a GNSS fix, the beacon TX (ID and position), and a short
     listen window for the ground.
  5. It appends a record to the SD log.
  6. It saves its state.
  7. It asks the PB to cut its power for X seconds.
- **Floor.** Zero on the RF board between cycles. Only the PB's sleep
  current and its switch remain (open question 18).
- **Boot energy.** A normal boot takes about 1 s at about 40 mA (40 mA·s), and
  the SD write about 0.1 s at about 60 mA (6 mA·s) *(est.)*. The TCXO starts
  through the LR2021 LDO on every boot (the H7 boots on HSI, then switches to
  HSE). The pending-image confirmation (section 2) is never done in this mode.

**Persisted state: format and integrity.**

- **Where.** Two 4 KB HyperFlash parameter sectors, A and B, that are
  **not** bootloader-locked (review M8): the application writes them every
  cycle. Or records in the existing persistent store.
  - They are separate from any sectors the bootloader locks for the recovery
    secret (section 8).
  - The keys and the recovery secret themselves stay where section 8 puts
    them. This record holds only state.
- **Record**, 64 B, little-endian:

  | Field | Bytes |
  |---|---|
  | magic `RSLP` | 4 |
  | format version | 1 |
  | mode (0 awake, 1 recovery sleep, 2 stop requested) | 1 |
  | flags | 2 |
  | record sequence | 4 |
  | cycle count | 4 |
  | period (s) | 4 |
  | listen window (ms) | 2 |
  | TX power step | 1 |
  | profile id | 1 |
  | last fix: time (Unix s), latitude and longitude (1e-7 deg), altitude (dm), fix quality, number of satellites | 16 |
  | SEDSnet epoch counter (the PQ case-2 power-loss path: incremented and saved **before** the first TX of every boot) | 4 |
  | highest accepted ground-command sequence (anti-replay across power cuts) | 4 |
  | SD log position (file index, record index) | 8 |
  | reserved | 4 |
  | CRC32 over all bytes before it | 4 |

- **Writing.** Records are appended in the active sector. When the sector is
  full, the next record goes into the other sector, which is erased first.
- **Reading at boot.** Scan both sectors. The valid record (magic, version
  and CRC all good) with the highest sequence wins.
  - A power cut in the middle of a write leaves a record with a bad CRC. It is
    ignored, and the previous record stands.
  - A cut during an erase only hits the sector that is not active.
  - With no valid record at all, the board comes up **awake** in normal mode
    and reports it.
- **Wear.** Each cycle writes about two records: the epoch at boot, and the
  state before sleep. At 64 records per sector, a sector is erased about once
  every 32 cycles. At 100k erase cycles *(typical NOR; verify for the
  S26HL512T)* that is about 12 years at a 60 s period.
- **The phase after a power cut comes from this record** (review H7a). The
  FC may itself be off, so the RF board's application never assumes a live
  flight state. A **mode = 1** record is cleared (mode set to awake, written
  at once) on any of these:
  - a PB REFUSE for phase;
  - any pre-launch or flight evidence: an FC or VB state other than Landed or
    Recovery on CAN, the umbilical connected, a station heard on the home
    profile reporting a pre-launch state, or a fill, arm or Launch sequence
    seen;
  - an operator "stop sleeping".

  A stale record therefore cannot carry recovery sleep into a pad session, a
  reflight or a battery swap. The PB's own phase check (below) is the second,
  independent barrier.

**PB sleep-request protocol** (SEDSnet over CAN; application-declared types).

0. **Entering recovery sleep.** The ground's authenticated
   `ENTER_RECOVERY_SLEEP` command (an application-declared critical type) is
   addressed to **both** the RF board and the PB, as SEDSnet endpoints.
   - The PB verifies it itself and persists "recovery sleep authorised" with
     its own monotonic sequence.
   - Without that record the PB refuses every sleep request. This is how the
     PB knows sleep was entered by an authenticated command (review M8).
   - "Stop sleeping" also goes to both, and clears the PB's record.
   - **The PB clears its record on the same pre-launch or flight evidence as
     the RF record**: an FC or VB state other than Landed or Recovery on CAN,
     the umbilical connected, a fill, arm or Launch sequence, or a PB phase
     that is not Landed or Recovery.
1. `RECOVERY_SLEEP_REQUEST {duration_s, cycle, state_seq}`, RF → PB. This is
   an application-declared critical command type under the PQ critical-type
   MAC (PQ 14.3, 14.4).
2. The PB checks, in order:
   - **its live phase allows it** (rule S1), never a phase restored from
     flash:
     - the FC's current state on CAN when the FC is present;
     - if the FC is silent, the PB's own in-RAM phase from this power
       session;
     - after a PB reset with no FC heard, the PB refuses, and the RF board
       stays awake;
   - it holds the "recovery sleep authorised" record;
   - **freshness**: `cycle` and `state_seq` are each **strictly greater**
     than the last values the PB accepted. They need not be exactly + 1, so a
     torn RF record or a lost COMMIT cannot desynchronise them. The PB keeps
     both monotonic in its own flash. A replayed request is refused, and every
     refusal is reported (CAN/SEDSnet event + the PB log);
   - `duration_s` ≤ the PB-side maximum (provisioned on the PB, for example
     3600 s; open question 18);
   - `duration_s` ≥ a minimum (for example 5 s).

   It replies `RECOVERY_SLEEP_ACCEPT {duration_s, cycle}` or a
   `…_REFUSE {reason}`.
   **What the RF board does after a REFUSE** (re-review residual 3). It logs
   the refusal to SD, reports it in its next beacon, and then acts on the
   reason:
   - **phase, or not authorised**: it sets mode = awake in its record and
     stays awake on the home profile;
   - **duration out of range**: it clamps to the PB's limits (sent in the
     REFUSE) and retries once at once;
   - **stale `cycle` or `state_seq`**: it advances both above the PB's
     reported values and retries once;
   - **a second refusal, or any other reason**: it stays awake for this
     period and tries again at the next one. After 3 consecutive refusals it
     sets mode = awake.
3. After the accept, the RF board flushes the SD log, writes the state record,
   and sends `RECOVERY_SLEEP_COMMIT {cycle}`.
4. The PB cuts power within 100 ms and starts its timer for `duration_s`.
   - **If power is not cut** within 2 s of the COMMIT (review H7b), the RF
     board logs it and resumes normal awake operation on the home profile.
     It never idles awake but dead.
   - It makes a new request after one full period. Its state record shows
     the missed cut.
5. **Default wake.**
   - When the timer expires, the PB **always** powers the RF board.
   - If an accepted request is not committed within 10 s, the PB leaves the
     power on.
   - If the RF board is powered and sends no request, it simply stays
     powered.
   - If the PB resets, it comes up with the RF board powered.
   - So if requests stop arriving, the board stays awake. It is never left off.
   - **Hardware requirement** (review H7c; section 9, item 5b): the RF
     board's power switch must **default on**. Its enable is pulled to on,
     and the PB actively holds it off. The PB's watchdog must also run in its
     low-power mode. Only then does a PB crash or brown-out during a sleep
     end with the RF board powered.
6. **Link-loss reactions** (review M8). The planned periodic RF silence
   after landing must not trigger the AB/VB link-loss reactions, or the FC's
   ground-timeout reaction.
   - The link-loss abort rules apply pre-launch (including Idle).
   - Recovery sleep is allowed only in Landed or Recovery (S1), so they do
     not overlap.
   - Confirming this on each board is open question 19.

**SD log, one record per cycle.** It is an append-only file with records
carrying a CRC:

- cycle count and boot time;
- GNSS fix and its time;
- battery and rail voltages;
- RSSI, SNR and frequency error of any ground frame heard;
- ground commands accepted or refused;
- the requested sleep duration and the PB's answer;
- estimated energy used.

The file is synced before the COMMIT. An SD failure is logged in the state
flags and reported in the beacon. It never stops the cycle.

**What the ground can change in the listen window.** Each change is an
authenticated command (an application-declared critical type, PQ 14.3/14.4),
checked against the stored ground-command sequence. It is saved in the state
record before it is acknowledged, so it survives the next power cut.

- **Period.** Within the RF board's limits and the PB's maximum.
- **Listen window length and TX power step.** Within the regional table.
- **"Stop sleeping."** The mode goes back to awake. The board stays powered
  in full mesh on the home profile and sends no more sleep requests.
- **"Stay awake for N minutes."** The board stays awake for a ground team
  closing in, then resumes the cycle.
- **"Send extra beacons now."** For direction finding at close range.

**GNSS.** Each cycle starts GNSS from cold power. The saved last fix and time
help: they enable aided or warm starts on many receivers. But a full cold fix
(about 900 mA·s) every cycle would wipe out the gain. So option C wants
either a GNSS backup supply (V_BCKP) kept on by the PB, giving hot starts, or
a fix only every Nth cycle, sending the stored position in between (hardware
question, section 9).

**Flight beacon chain:** not needed (same as B).

### 7.3 Energy, battery life and time to locate

Energy per cycle: A = 5.9 mA·s per window plus 94.4 mA·s per location frame;
B = 94.4 mA·s; C = 140.4 mA·s (B plus a normal boot and the SD record), or
980.4 mA·s with a GNSS cold fix.

Battery life on 1000 mAh, in hours, at three board floors (*all estimates*):

| Period (T_l for A, T_b for B/C) | A, floor 0 / 1.5 / 10 mA | B, floor 0 / 1.5 / 10 mA | C (no floor), GNSS hot / cold |
|---|---|---|---|
| 10 s | 462 / 273 / 82 | 106 / 91 / 51 | 71 / 10 |
| 30 s | 565 / 306 / 85 | 318 / 215 / 76 | 214 / 31 |
| 60 s | 598 / 315 / 86 | 636 / 325 / 86 | 427 / 61 |
| 300 s | 628 / 323 / 86 | 3178 / 551 / 97 | 2137 / 306 |

A's location frames go every 60 s, so its column flattens out at long T_l.

Reading the table:

- **With the board floor as drawn (8–15 mA), the period barely matters.** All
  options last about 3–4 days, because the floor dominates.
- **With the gating changes (1–2 mA)**, B at 300 s gives about 23 days.
- **C removes the floor**, at the cost of a full boot every cycle. At 60 s
  it gives about 18 days (427 h), and at 300 s about 89 days, if GNSS hot
  starts are kept. It beats B whenever B's floor is above about
  (140.4 − 94.4)/T_b mA, which is 0.77 mA at 60 s. So it beats B even with
  the gating changes.
- **A pays for listening on top of its location frames.** It wins only when
  the ground must reach the rocket much more often than the rocket needs to
  report.

**Time to locate and time to command, ground side:**

| | First position after the ground starts listening | Ground command reaches the rocket | Rocket hardware | Ground hardware | Flight beacon chain needed |
|---|---|---|---|---|---|
| A | ≤ T_r | ≤ T_l + one beacon frame | LR2021 RX duty cycle (R1) or the chain as a receiver (R2) | beacon chain TX (or the LR2021) | only with R2 |
| B | ≤ T_b + fix time | ≤ T_b + 0.3 s window | LR2021 only | LR2021, continuous RX | no (optional DF carrier) |
| C | ≤ T_b + boot (about 1 s) + fix time (hot about 2 s; cold about 30 s) | ≤ T_b + boot + fix + 0.3 s | LR2021 only; PB switches power | LR2021, continuous RX | no (optional DF carrier) |

- **Missed exchanges.** With loss *p* per exchange, the chance the ground has
  still not heard the rocket after k cycles is *p*^k.
- **The rocket's first position after landing** needs one GNSS fix: hot if
  GNSS stayed powered through flight, which it does.

### 7.4 What each option needs from the hardware

- **A.** A ground beacon chain (and maybe an external DAC), plus a flight
  receive path (R1 needs no extra hardware; R2 needs the chain populated as a
  receiver). The band must be chosen (open question 9).
- **B.** Nothing extra. The beacon chain is not needed on the flight unit at
  all. The sleep floor matters, so the sketch's gating changes are what make
  B last.
- **C.** A PB-switched supply to the RF board that defaults on, with the
  wake timer on the PB and the PB watchdog running in low-power mode,
  a GNSS backup supply (or sparse fixes), two HyperFlash parameter sectors
  (or persistent-store space) for the state record, and the SD card. Normal
  boot is used; no fast-boot path. The TCXO comes from the LR2021 LDO, so its
  start-up is inside every boot.
- **An optional direction-finding carrier** (for B or C): the flight unit's
  beacon chain could send a short ASK/FSK tone after each LoRa beacon, for
  handheld DF gear. Only if Rylan wants DF. It adds the chain's PA energy per
  cycle.

### 7.5 Safety rules (all options; for Rylan to confirm)

- **S1.** Sleep or power-cycling only in application-declared phases after
  landing and recovery (for example Landed, Recovery). **Never pre-launch,
  never in flight.**
  - The phase comes from the application, never from the driver.
  - In C, **both** the RF board's application and the PB's application must
    be in an allowed phase.
  - A request in any other phase is refused and logged.
- **S2.** A missed wake or a missed ground reply keeps the same schedule. The
  node **never moves to a deeper sleep or a longer period on its own**. Only
  an authenticated command changes the period. (Whether a battery-low rule
  may lengthen it is open question 13.)
- **S3.** The ground can always reach the rocket within one period (the table
  in 7.3), and location beacons keep going for as long as the mode lasts.
- **S4.** Sleep, wake, power-cycle and period commands are an
  application-declared critical type under the PQ critical-type MAC and
  command authentication (PQ 14.3, 14.4). Nobody without the keys can put the
  rocket radio to sleep, or keep it awake to drain the battery.
- **S5 (C).** The PB cuts the RF board's power only after an
  authenticated, accepted and committed request. The duration is capped by
  the PB's maximum. The PB always restores power when the timer expires, and
  on its own reset. If requests stop arriving, the board stays awake.
  Failure means awake, never off.
- **Driver role in every option.** The driver only runs the duty cycle it is
  given (`enter_duty_cycle` / `exit_duty_cycle`). The beacon and location
  contents are generic SEDSnet frames declared by the application.

### 7.6 GNSS PPS and time

- **PPS.** The PPS goes to an H7 timer input capture. Its edges discipline the
  board's SEDSnet time-sync source (a GNSS-disciplined time source in the
  election, PQ 9.1).
- **Radio stamps.** The LR2021 TX/RX timestamps (31.25 ns) give slot timing
  well within the 0.4 ms guard.
- **Holdover.** On the 500 ppb TCXO: 0.5 µs/s, so 5 µs after 10 s.
- **Position.** GNSS provides the recovery location and the ranging in 5.2.
- **Fallback.** Without GNSS, time comes from SEDSnet time sync as today.

---

## 8. Provisioning

**What a new board needs.**

- Its radio configuration:
  - regulatory region;
  - allowed bands and channel list or hop table seed;
  - maximum conducted power per band and antenna gain;
  - the profile table and the home profile;
  - network id;
  - per-board front-end calibration (detector curves, PA gain).
- Its node identity and keys:
  - link node id;
  - the PQ enrolment secrets (wrap-chain heads, stream-chain heads, the
    critical keys in the write-once page);
  - the **per-board recovery secret** in its own double-buffered page pair
    (PQ 10.7, 15.2).

**At the bench (first time).**

- LaunchCore's provisioning flow (`docs/provisioning.md`): the flash tool
  sends an LCRP `PROV_*` record that the bootloader checks and stores in
  internal flash (`provision_base`):
  - magic `LCPV`, version 1, sequence, device-UID binding;
  - tag/length entries; Ed25519 signature;
  - ≤ 1024 B by default.
- The application reads it with `launchcore_provision_get()`. Proposed tags
  in the free board range `0x8000–0xFFFE`:
  - `0x8001` regional limit table;
  - `0x8002` profile table + home profile;
  - `0x8003` link node id + network id;
  - `0x8004` front-end calibration.
- The PQ secrets follow PQ 15.2. The provisioning host draws and installs
  them, then erases its copies (PQ 15.4).
- **Recovery secret.** Internal flash has no free sector for its own page pair
  (sketch section 5). There are two options (open question 16):
  - (a) records in the existing persistent store (LaunchCore K/V);
  - (b) HyperFlash 4 KB parameter sectors, which the bootloader can lock until
    reset.

  Secrecy is the same under the PQ threat model (physical access out of
  scope). Integrity comes from signed OTA and every-boot checks.

**Over the network (later changes).**

- A radio-configuration update is an authenticated SEDSnet command, signed
  under the N0/N7 operational ML-DSA-44 keys (PQ 5.2, 15.3).
- It is applied only outside the PQ critical window and outside the
  application's critical phases.
- It is staged as a new LaunchCore provisioning record sequence, activated at
  a cycle boundary, and kept for fallback: if the node loses contact after
  activation, it reverts to the previous record after the 5.3 timeouts.

**Where it lives.**

- Internal flash: the LaunchCore provisioning record (radio config), the PQ
  write-once page (critical keys) and the PQ rotating store, if space allows
  (sketch section 5).
- The recovery secret goes in (a) or (b) above. In HyperFlash, the sectors
  are locked by the bootloader until reset.

**Local enforcement.** The driver checks every profile and power against the
regional table, and refuses to transmit without one (2.3).

---

## 9. Hardware assumptions to confirm

1. PA and LNA rails and enables default off through hardware pulls before
   firmware runs.
2. HMC7992 switching time and whether switch states can be read back; PA bias
   settle time t_pa; external PA gain, saturated power and current; LNA gain
   and current.
3. Detector type, dynamic range and settle time; the coupler coupling factor;
   the ADC channels used.
4. The TCXO is powered only from the LR2021's LDO. Is there an LSE crystal for
   the H7 RTC in sleep?
5. Beacon chain: band, PA power, modulation fitted (DSB ASK, SSB/DSB FSK),
   whether its IF needs an external DAC; and, depending on the option
   (section 7), whether it is populated on the flight unit at all (A with R2:
   as a receiver; B/C: only for an optional DF carrier).
5a. Option C: a PB-switched supply to the RF board and a PB wake timer; a
   GNSS backup supply (V_BCKP) kept by the PB; the HyperFlash parameter
   sectors' erase endurance.
5b. Option C: the RF power switch defaults **on** (enable pulled on, PB
   actively holds it off), and the PB watchdog runs in its low-power mode.
6. GNSS part, its current per fix and hot-start time; the PPS pin.
7. Flight battery capacity and voltage, and which rails the SIS line feeds.
8. LR2021 FIFO size configured (256 B or 1 KB), and the DIO used for
   hardware-timed TX.
9. Whether the three boards are identical hardware (GS, RRLS and flight
   differing only by provisioning, with the beacon chain populated per the
   option chosen in section 7).
10. The sketch's own 26 questions (`~/sim-scratch/lr2021-board-sketch.md`,
    section 7), including the 8 MB PSRAM, the DAC sharing, the 5V5 gating
    that also cuts CAN and the REF35300, and the 12V0 enable order.

## 10. Open questions for Rylan

1. Image signatures: Ed25519 (LaunchCore 3.0) now, ML-DSA-44 when the PQ
   stages land? Same for the provisioning records?
2. SparkCore: run the full HwTest as a separate image booted on request
   (K/V flag or BOOT0), plus a POST subset in the main image every boot?
3. When does a pending image confirm itself: after it is heard by a peer, or
   after 60 s of clean RX with no peer?
4. External PA and LNA figures and the PA bias settle time (section 9, item 2)?
5. Allow the driver's one local PA self-protection (6 dB back-off at extreme
   reflected power), or should even that be the application's?
6. Use Semtech USP's LR20xx driver under Clear BSD (no patent grant)?
7. Link-control MAC length: 8 B (chosen), or 16 B at more air cost on LoRa?
   Derive the key from the PQ critical-type MAC material (proposed)?
8. RFD900x interop: (A) GS bridge, (B) fly both RF boards for the
   transition flights (recommended first), or (C) full replacement?
9. Beacon and post-landing mode: option A (ground transmits, rocket listens),
   B (AirTag style, rocket transmits then listens briefly) or C (B with the
   PB power-cycling the RF board)? Band: 902–928 MHz, 433 MHz, or another?
   For A, the flight receive path: R1 (the LR2021) or R2 (the chain as a
   receiver)? Is a DF carrier wanted?
10. Battery capacity (1000 mAh is only an example), and the H7, GNSS and
    regulator currents, to turn section 7.3 into real battery life.
11. Is an LSE fitted for the H7 RTC in sleep?
12. In sleep, 5V5 off cuts CAN and the REF35300. Is the AV bay off CAN in
    sleep acceptable, or should 5V5 stay on (about 8–15 mA floor)?
13. Rule S2 says never a deeper sleep without a command. Should a battery-low
    rule be allowed to lengthen the period?
14. Confirm the profile-safety rules P1–P3 (5.4) and the sleep rules S1–S5
    (7.5), including the example bounds (1500 ms safety latency, 3000 ms
    liveness).
15. Is the home profile LoRa SF7/500 (S3)? It meets P2: W_abort 497 ms, and
    5 losses for a 3 s timeout. SF9/500 is demoted to failing-link only.
16. Recovery-secret storage: (a) the persistent store, or (b) locked
    HyperFlash parameter sectors?
17. v1 with one mesh-wide profile, and per-neighbour profiles later?
18. Option C: the PB's own sleep current and switch; the PB-side maximum
    and minimum sleep durations (example 3600 s / 5 s); the 10 s commit
    timeout; and the list of ground-changeable settings (period, window,
    power, stop sleeping, stay awake, extra beacons)?
19. Option C: confirm that no link-loss reaction runs in Landed or Recovery
    (6. in the PB protocol).
    - VB already meets this: its heartbeat abort needs
      `board_launch_latch_is_set() == 0` and a state above Idle
      (`ValveBoard26 Core/Src/thread_comm.c:822-838`), so pre-launch only.
    - FC and AB are still to be confirmed.
20. Failing-link step-downs in critical phases use a 2-cycle commit lead, S2b
    (GFSK) is out of the critical set, and S3 → S4 is accepted as beyond the
    liveness bounds (5.3)? OK?

## Review mapping (revision 2)

| Review item | Where it is addressed | Change |
|---|---|---|
| H5 a node that missed every COMMIT was stranded | 5.3 item 5 | Straight-to-home fallback for every node; the root goes home when any listed node is silent for T_lost (always in critical phases) |
| H6 the SF9/500 home profile failed P2 | 3.3 heartbeat table, 4.2, 5.4, OQ 15 | The heartbeat analysis is corrected for S > 500 ms (SF9/500 needs only 2 losses); the home profile is now S3 (SF7/500); the critical set is S0–S3 |
| H7a a stale mode = 1 record | Option C, persisted state | The phase after a power cut comes from the record; the record is cleared by a PB refusal, any pre-launch or flight evidence, or "stop sleeping" |
| H7b power not cut after COMMIT | Option C, protocol step 4 | The RF board resumes awake after 2 s and logs it |
| H7c a PB reset must leave the RF board powered | Option C step 5, section 9 item 5b, 7.4 | Hardware requirement: switch defaults on, PB watchdog in low-power mode |
| M7 worst stranding of 6 s | 5.3 item 5 | Bound ≤ 1.2 s; heartbeat gap ≤ 2.1 s, under 3 s (FC) and 5 s (AB/VB) |
| M8 locked sectors, PB freshness and authorisation, link-loss | Option C persisted state, protocol steps 0, 2 and 6, OQ 19 | Unlocked state sectors; monotonic cycle and state_seq on the PB; the PB verifies `ENTER_RECOVERY_SLEEP` itself; link-loss rules are pre-launch only |
| LOW option C wear | Option C, persisted state | About 2 records per cycle, about 12 years at 60 s |
| LOW 4.3 regulatory | 4.2, 4.3 | LoRa 500 kHz DTS marked "measure"; the 25-channel case corrected to 0.4 s per 10 s at 0.25 W |
| Data region and yields (follows from H1 in radio-link-classes) | 3.2 | Fixed safety reservations plus an adaptive data region |
| VREFBUF note | – | Ignored per Rylan (msg551): the ban does not apply to this board |

### Revision 3 (re-review)

| Re-review item | Where it is addressed | Change |
|---|---|---|
| M7 convergence bound left out S4 and the whole outage | 5.3 item 5 (table), 5.4, OQ 20 | Full heartbeat-gap accounting (pre-switch silence + commit lead + convergence); k = 2 for failing-link step-downs; S2b removed from the critical set; S3 → S4 stated as beyond 3 s and 5 s |
| H7/M8 residual 1, PB phase | Option C, protocol steps 0 and 2 | The PB phase check is live (FC on CAN, else in-RAM, else refuse); the PB record is cleared by the same pre-launch evidence |
| H7/M8 residual 2, freshness | Option C, protocol step 2 | Strictly greater, not exactly + 1; refusals reported |
| H7/M8 residual 3, after REFUSE | Option C, after step 2 | Actions per refusal reason; after 3 refusals, awake |
| H7/M8 residual 4, link-loss | OQ 19 | VB confirmed pre-launch only (`thread_comm.c:822-838`); FC and AB to confirm |
