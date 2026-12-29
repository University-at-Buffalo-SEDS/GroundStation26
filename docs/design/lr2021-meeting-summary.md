# New LR2021 radio boards: one-page summary

**What.** We are building three new radio boards from one design: one in the
rocket, one at the ground station, and one at the RRLS. Each has:

- an STM32H735 processor;
- a Semtech LR2021 radio, using its high-frequency path in the **2.3 GHz
  range** (the sub-GHz path is not used);
- an amplifier and antenna-health sensing;
- GNSS;
- a separate beacon transmitter (used on the rocket only): TX-only, a
  last-resort locator picked up by hand with a VNA, not used for
  coordination.

Today's RFD900x radios (900 MHz, unchanged) stay in use until this design
is finished.

**Why.** The LR2021 can switch between fast modes for short range and very
robust modes for long range. The link can then carry much more data close
in, and still hold on far away.

**How the pieces divide.**

- The radio firmware only decides when to transmit and how to pack messages
  on the air.
- SEDSnet decides which message goes next.
- The application decides policy, such as repeating an ABORT or going to
  sleep after landing.
- The radio never reads message contents.

**Start-up.**

1. The bootloader checks the signed firmware.
2. The board tests itself: clocks, memory, radio, amplifier off, sensors.
3. The radio starts in receive on a safe default mode.

Any fault that could make it transmit wrongly blocks transmitting. Other
faults are reported.

**Choosing a radio mode.**

- The radio uses a ladder of modes, from fast (FLRC) to robust (LoRa).
- It steps down quickly when the signal gets weak, and steps up slowly.
- Mode changes are agreed and authenticated. If anyone loses contact,
  everyone falls back to the same safe mode.
- During critical phases the mode only changes if the link is failing, and
  only to modes that keep ABORT and the flight computer's 3-second link
  check working.
- The mode figures now come from the LR2021's 2.4 GHz datasheet tables.
  Receivers there are about 3 dB less sensitive than at 915 MHz. Airtimes,
  and so the ABORT and 3-second bounds, are unchanged.

**Open: which band.**

- **2.4 GHz ISM** (2400–2483.5 MHz, FCC §15.247): licence-free, encryption
  allowed, shared with Wi-Fi.
- **Amateur 13 cm** (2300–2310 / 2390–2450 MHz, Part 97): needs a licensed
  control operator, and messages may be authenticated but **not encrypted**
  on air. That changes the plan for sealed (encrypted) traffic.
- Either way, the external amplifier sets the transmit power (the LR2021
  itself gives at most +12 dBm here). Its output, the antennas, and the
  extra path loss at 2.3 GHz still need working out.

**After landing (needs a decision between B and C).**

The main radio stays the only link after landing (option A, a ground
beacon the rocket listens for, is dropped).

- **B.** AirTag style: the rocket wakes, says where it is on the main radio,
  listens briefly, and sleeps again.
- **C.** Like B, but the Power Board switches the radio board fully off
  between wake-ups.
  - The board remembers its state, does its job and logs to SD, then asks to
    be switched off for a while.
  - The Power Board always switches it back on.

In both options there is no sleeping before launch or in flight, and if
anything goes wrong the board stays awake.

**Facts worth knowing.**

- The LR2021's BPSK mode can only transmit, so it can't be used between two
  LR2021s.
- An LR2021 cannot talk directly to an RFD900x.
- Semtech's driver is free to use (Clear BSD licence) but gives no patent
  rights.
- Some sleep and battery figures depend on parts and battery size that
  aren't chosen yet.

**For tomorrow.**

- The hardware questions in section 6 of the framework: radio pin hookup,
  TCXO power, amplifier parts, the beacon DAC, GNSS, the 12 V rail, missing
  pins, sleep power.
- The 22 "to discuss" items in section 7 (21: the band; 22: amplifier
  power, antennas, Wi-Fi).
- See `lr2021-rf-driver-plan.md` for the framework.
