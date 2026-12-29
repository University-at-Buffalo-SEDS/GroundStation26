# New LR2021 radio boards: one-page summary

**What.** We are building three new radio boards from one design: one in the
rocket, one at the ground station, and one at the RRLS. Each has:

- an STM32H735 processor;
- a Semtech LR2021 radio;
- an amplifier and antenna-health sensing;
- GNSS;
- a separate beacon transmitter (used on the rocket only): TX-only, a
  last-resort locator picked up by hand with a VNA, not used for
  coordination.

Today's RFD900x radios stay in use until this design is finished.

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
- The 20 "to discuss" items in section 7.
- See `lr2021-rf-driver-plan.md` for the framework.
