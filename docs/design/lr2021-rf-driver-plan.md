# LR2021 RF board: radio driver plan

Status: **plan only, for Rylan's approval** (msg549). There is no schematic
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
- **Separate beacon transmitter** (used on the ground boards, 7.1). PLL +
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
  A/B verify-at-boot with execute-in-place from HyperFlash, and the
  "never enable VREFBUF" rule enforced by a test. Its pieces are the starting
  point. This board swaps the OCTOSPI ports (remappable).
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
  clock. **A ground board's beacon TX needs the LR2021 oscillator running.**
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
- **SLEEP.** The post-landing duty cycle (section 6.4).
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
- **Yields cost little here.** A YIELD is about 10 B, which takes 0.2 ms on
  FLRC 650. So tail grants to ground nodes (round-robin among nodes with
  backlog) are allowed on LR2021 profiles.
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

**HEARTBEAT vs the FC's 3 s timeout.** A timeout needs m consecutive losses
with (m + 1)·500 + S ≥ 3000 ms (radio-link-classes 11.1).

- FLRC: m ≥ 5.
- SF9/500: m ≥ 4.
- SF11/500 and SF12/500: at S ≥ 2.5 s, **one** loss already breaks 3 s.

So **SF11 and SF12 are recovery-only profiles** and never used while the FC
is counting ground liveness (section 5.4).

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
| S3 | LoRa SF7 / 500 kHz | 5.47 kb/s | −122 dBm | 29.5 ms | 99.9 ms | DTS (BW 500 kHz) |
| S4 | LoRa SF9 / 500 kHz | 1.76 kb/s | −127.5 dBm | 97.5 ms | 312.6 ms | DTS; **home profile** |
| S5 | LoRa SF11 / 500 kHz | 0.54 kb/s | −133 dBm | 328.7 ms | 1045.5 ms | DTS; recovery only |
| S6 | LoRa SF12 / 500 kHz | 0.29 kb/s | −135.5 dBm | 616.5 ms | 1927.2 ms | DTS; recovery/beacon only |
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
takes effect at a cycle boundary agreed at least 4 cycles ahead (5.3). At S4
that is ≥ 4 s; at S1, ≥ 200 ms.

### 4.3 Regulatory limits that matter (US; Part 15)

**902–928 MHz, 15.247:**

- **Digital modulation (DTS)**: 6 dB BW ≥ 500 kHz. Limits: **1 W conducted**,
  PSD ≤ 8 dBm per 3 kHz, no hopping.
  - LoRa at BW 500 kHz: 8 + 10·log₁₀(500/3) ≈ 30.2 dBm, so the PSD limit is
    not binding.
- **Otherwise frequency hopping**: ≥ 50 channels with dwell ≤ 0.4 s per 20 s
  (or ≥ 25 channels if the 20 dB BW ≥ 250 kHz), 1 W with ≥ 50 channels.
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
5. **Fallback.**
   - After a switch, a node that hears no frame from the root (ground) or no
     listed node (root) within **T_lost = max(3 cycles of the new profile,
     1 s)** reverts to the previous profile.
   - If it still hears nothing within **T_revert = max(3 cycles of the
     previous profile, 2 s)**, it goes to the **home profile** (S4,
     provisioned) and stays there, listening, until it hears the root.
   - The root does the same. Everyone therefore converges on home.
   - **Worst stranding time** = T_lost + T_revert + one home cycle. At S1 → S0
     that is 1 + 2 + 1 = 4 s.
   - A bad switch can never strand the link: every node has a timeout back to
     a common provisioned profile.
6. **Authentication.**
   - PROPOSE, ACK, COMMIT, JOIN and the sleep/wake commands (section 6) carry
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
- With the example numbers, the critical set is **S0–S4**. S5 and S6 are
  recovery-only.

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

## 7. Beacon, sleep and recovery

### 7.1 Who transmits the beacon (resolved, msg550)

**The GS and RRLS ground boards transmit the beacon. The flight board
listens.** (An alternative reading, a rocket-transmitted direction-finding
beacon, was raised and is resolved by msg550.)

- **On the ground boards**, the separate beacon chain transmits: DAC IF →
  single-ended-to-differential buffer → PLL/mixer → 4:1 balun → PA, on its own
  SMA.
  - It needs the LR2021 oscillator running, because the TCXO feeds the beacon
    PLL.
  - Its IF may need an external DAC (section 1.2).
- **On the flight board**, the beacon needs a receive path. There are two
  options (hardware question, section 9):
  - **(R1, preferred if the band allows) the LR2021 itself.** The ground
    beacon uses a modulation the LR2021 can demodulate:
    - FSK/GFSK (the chain's FSK mode), or OOK/ASK (the LR2021 has an OOK
      receiver; DS T3-8, OOK RX 1.2 kb/s–2 Mb/s);
    - on a band inside the LR2021's LF path (150–960 MHz).

    The rocket then listens with the LR2021's hardware **RX duty-cycle mode**
    (sleep ↔ RX on its RTC; DS "Rx Duty Cycle Mode"), and needs no extra
    hardware.
  - **(R2) the beacon chain populated as a receiver** on the flight unit: a
    mixer down to an IF sampled by the H7 ADC. This is needed only if the
    beacon band or modulation is outside what the LR2021 can receive. It costs
    the H7 awake time and ADC processing in every listen window.
- **Band: open** (open question 9). Options:
  - **(a) the same 902–928 MHz band** as the link: simplest, and receivable by
    R1;
  - **(b) 433 MHz ISM** (US Part 15.231/15.240 periodic-transmission limits are
    very low power): better ground propagation, still inside the LR2021 LF
    path;
  - **(c) a licensed or amateur band**: only for unencrypted beacons, since
    Part 97 forbids obscured content; authentication-only would need checking.

### 7.2 Beacon profile and content

- **Profile.** The most robust mode the flight receiver can take:
  - with R1 on 915 MHz: **LoRa SF11/500** (−133 dBm, DTS, no dwell limit) if
    the ground transmits LoRa from its LR2021;
  - or FSK/OOK from the beacon chain at a low rate. For example FSK at
    4.8 kb/s is −121.5 dBm (DS T3-14). This is narrowband, so it must hop or
    stay inside the 0.4 s per 20 s dwell on 915 MHz.
  - A 40 B LoRa SF11/500 frame takes 246.8 ms. A 40 B FSK 4.8 kb/s frame
    takes (40 + 11)·8/4800 = 85 ms *(overhead est.)*.
- **Content: generic SEDSnet frames only.** The driver has no application
  logic. The frames are the ground application's sleep, schedule and wake
  commands, which are authenticated (7.4), plus a beacon sequence number. The
  driver only knows "beacon profile, this listen schedule".
- **Period.** The ground beacon repeats every **T_g**, which is shorter than
  the rocket's listen window (7.4). The listen window then always contains at
  least one beacon, and the rocket needs no tight time sync while asleep.

### 7.3 Power budget, rocket radio after landing

From DS T3-4 to T3-6. **These are LR2021 figures only.** The board's sleep
floor (H7, regulators, CAN transceivers and the REF35300 on 5V5) is about
**8–15 mA as drawn, and about 1–2 mA with the sketch's gating changes**
*(est.)*. That floor dominates every row below except continuous RX.

| Mode | Current (LR2021) | Notes |
|---|---|---|
| continuous RX (LoRa SF7, 500 kHz; FSK 4.8 kb/s 5.6 mA) | 5.9 mA | DS T3-6 |
| TX +22 dBm (915 MHz) | 105 mA | DS T3-5 |
| TX +14 dBm | 27 mA | DS T3-5 |
| sleep, retention + RTC | 1.4 µA | DS T3-4 |
| sleep → standby (warm) | 1 ms at 1.21 mA | DS T3-23, T3-4 |

The rocket does two things while asleep:

- **(i) Listen windows for the ground beacon:** W_l every T_l, at 5.9 mA.
- **(ii) A recovery location frame:** one 40 B LoRa SF11/500 frame every T_r,
  at +14 dBm. That is 246.8 ms × 27 mA = 6.66 mA·s per frame.

Average LR2021 current = 5.9·W_l/T_l + 6.66/T_r (mA).

| Listen W_l / T_l | Location every T_r | LR2021 average | Life per 1000 mAh (LR2021 only / with a 1.5 mA floor / with a 10 mA floor) |
|---|---|---|---|
| continuous | 30 s | 5.9 + 0.22 = 6.12 mA | 163 h / 131 h / 62 h |
| 1 s / 10 s | 30 s | 0.59 + 0.22 = 0.81 mA | 1230 h / 433 h / 92 h |
| 1 s / 30 s | 60 s | 0.20 + 0.11 = 0.31 mA | 3230 h / 552 h / 97 h |
| 1 s / 60 s | 300 s | 0.10 + 0.02 = 0.12 mA | 8330 h / 617 h / 99 h |

For each listen window:

- The window must be longer than T_g plus one beacon frame, so that it always
  catches a beacon. With W_l = 1 s: T_g ≤ 0.75 s at SF11/500, or ≤ 0.9 s with
  FSK 4.8k.
- The ground beacon's own duty cycle (TX 246.8 ms per 0.75 s ≈ 33 %) is
  allowed on DTS LoRa. For a narrowband FSK beacon, the dwell rule caps it
  (hop or lower the duty cycle).

Clocks and rails:

- **Life scales linearly with battery capacity**, and the floor dominates.
  The battery capacity is open question 10; no capacity is specified in the
  RF or flight board repositories (checked read-only).
- **Clock in sleep.** The TCXO comes from the LR2021's LDO, so with the LR2021
  asleep the H7 has no HSE. The H7 runs from HSI (or LSE if fitted: open
  question 11) and restarts the TCXO through the LR2021 before any RX or TX.
  The LR2021's own RX duty-cycle mode uses its 32 kHz RC (DS §"Rx Duty Cycle
  Mode"), so it needs no TCXO between windows.
- **Rails in sleep.**
  - 12V0 (PA) off: the location frame at +14 dBm comes from the bare LR2021.
  - 5V5 off: this also cuts both CAN transceivers and the REF35300, so CAN to
    the AV bay is down in sleep. The application must accept that (open
    question 12).
  - 3V7 → 3V3D/3V3A/1V8 stay on.

### 7.4 Sleep and wake (application decides; driver runs the duty cycle)

- **Entering sleep.**
  - The ground application sends an **authenticated** sleep command: an
    application-declared critical type under the PQ critical-type MAC and
    command authentication (PQ 14.3, 14.4), carrying `{T_l, W_l, T_r,
    location TX power}`.
  - The flight node's application accepts it only if its own phase allows
    sleep (rule S1). It then tells its driver
    `enter_duty_cycle(listen: T_l/W_l on the beacon profile, location: T_r on S5)`.
  - The driver only runs the schedule.
- **During sleep.**
  - Every T_l: a listen window on the beacon profile.
  - Every T_r: wake → GNSS position (application) → location frame → sleep.
  - Location frames keep going for as long as sleep lasts.
- **Waking.**
  - The ground transmits the authenticated wake command on the beacon, every
    T_g, until it hears the rocket on the home profile.
  - The rocket's application verifies the command and tells the driver
    `exit_duty_cycle()`: TCXO up, full mesh on the home profile.
  - Local wake triggers (a power cycle, a button) always come up fully awake.

**Rules (for Rylan to confirm):**

- **S1.** Sleep only in application-declared phases after landing and
  recovery (for example Landed, Recovery). **Never pre-launch, never in
  flight.** The phase comes from the application, never from the driver. A
  sleep command in any other phase is refused and logged.
- **S2.** A missed wake keeps the same listen schedule. The node **never moves
  to a deeper sleep on its own**. Only an authenticated command changes T_l
  or T_r. (Whether a battery-low rule may lengthen them is open question 13.)
- **S3.** The GS can always wake the rocket at its next listen window.
  - **Worst-case wake latency** = T_l + one beacon frame + the TCXO and mesh
    start. For example T_l = 30 s → about 30.3 s with LoRa SF11, plus about
    1 ms TCXO *(est.)* and one home-profile cycle (1 s at S4).
  - With beacon loss *p*, and n = W_l/T_g beacons per window, the probability
    of still sleeping after k windows is *p*^(n·k).
- **S4.** Sleep and wake commands are authenticated, so nobody without the
  keys can put the rocket radio to sleep, or wake it to drain the battery.

### 7.5 GNSS PPS and time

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
5. Beacon: the ground boards' transmit chain (band, PA power, modulation
   fitted: DSB ASK, SSB/DSB FSK); whether its IF needs an external DAC; and
   the **flight board's beacon receive path**: R1 (the LR2021 on a matching
   FSK/OOK/LoRa profile) or R2 (the chain populated as a receiver).
6. GNSS part, its current per fix and hot-start time; the PPS pin.
7. Flight battery capacity and voltage, and which rails the SIS line feeds.
8. LR2021 FIFO size configured (256 B or 1 KB), and the DIO used for
   hardware-timed TX.
9. Whether the three boards are identical hardware (GS, RRLS and flight
   differing only by provisioning, and the beacon chain populated for TX on
   the ground boards and for RX, or not at all, on the flight board).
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
9. Beacon band: (a) 902–928 MHz, (b) 433 MHz, or (c) another band? And the
   flight receive path: R1 (the LR2021 on a matching profile, preferred) or
   R2 (a populated receive chain)?
10. Battery capacity, and the H7/GNSS/regulator currents in sleep, to turn
    section 7.3 into real battery life.
11. Is an LSE fitted for the H7 RTC in sleep?
12. In sleep, 5V5 off cuts CAN and the REF35300. Is the AV bay off CAN in
    sleep acceptable, or should 5V5 stay on (about 8–15 mA floor)?
13. Rule S2 says never a deeper sleep without a command. Should a battery-low
    rule be allowed to lengthen T_l or T_r?
14. Confirm the profile-safety rules P1–P3 (5.4) and the sleep rules S1–S4
    (7.4), including the example bounds (1500 ms safety latency, 3000 ms
    liveness).
15. Is the home profile LoRa SF9/500 (S4)? It meets the example 1500 ms bound
    for N = 3.
16. Recovery-secret storage: (a) the persistent store, or (b) locked
    HyperFlash parameter sectors?
17. v1 with one mesh-wide profile, and per-neighbour profiles later?
