# Radio slot grid (RFD900x ASYNC)

The AV-bay radio link (GS, RRLS and the rocket's RF board on one RFD900x ASYNC
network) shares the air in a fixed 200 ms turn locked to SEDSnet network time.
RF transmits first in each turn; the gap after its air is split into numbered
slots, so the GS and the RRLS never transmit at the same time as RF or as each
other, whether or not they heard RF's burst that turn. This implements steps
2–5 of `reports/Custom RF frontend mesh design.md` Part A (task list A6).

Code: `backend/src/comms/slot_grid.rs` (plan, clock, lock, beacon),
`backend/src/comms/rfd_capacity.rs` (`TurnGate::slot_gate`), Abort handling in
`backend/src/comms/air_turn.rs`. Tests: `backend/src/comms/slot_grid_tests.rs`.
RF side: RFBoard26 `docs/rfd900-air-budget.md`.

## The turn

| ms after the turn boundary | Who | What |
| --- | --- | --- |
| 0–60 | RF | starts UART writes (its burst, led by the beacon) |
| ≈15–115 | RF | on air |
| 106 | GS slot 0 opens | the Abort first (ABORT + FLIGHT_STATE=15), then routine frames; up to 120 B |
| 145 | RRLS slot 1 opens | HEALTH, mesh control, its repeat of the GS's Abort; up to 80 B |
| 176 | GS slot 2 opens | small routine writes (up to 49 B) |
| 200 | next turn | |

The times are when a slot opens for **writes** on the writer's network clock. A
write must start within 3 ms of the slot opening, or it waits for its next slot.
Its air starts after the UART bytes, S6 (10 ms) and the modem's TX setup.

### Guard arithmetic

A write of `n` bytes that opens at `t` is on air no earlier than `t + 14 ms`
(S6 10 ms + 4 ms minimum setup) and no later than

`t + 3 (start window) + n/11.52 (UART) + 10 (S6) + 7 (setup, 4 + 3 ms jitter) + (n + 20)·8/64 (air)` ms.

Each follower's network clock may be 4 ms off the GS (the time source): RF and
the RRLS each. Neighbouring air spans keep 1 ms more. So:

- slot 0 air starts after RF's latest air: 115 + 4 + 1 = 120 → opens at 106;
  120 B ends by 154;
- slot 1 (RRLS, up to 4 ms early) starts after 154 + 1 → opens at 145; 80 B
  ends by 185 on the RRLS clock, 189 on the GS's;
- slot 2 starts after 190 → opens at 176 and must end before RF's earliest
  next air (200 + 14 − 4 = 210, less 1): 49 B.

`slot_plan_guards_hold` checks every write size in every start-window position.
The Abort pair is 112 B (ABORT 79 B + FLIGHT_STATE 33 B with envelope and UART
header), checked by `abort_pair_fits_the_safety_slot_and_the_abort_fits_the_rrls_slot`.

A write larger than the slot it would start in waits for slot 0. A write larger
than slot 0 (a 192 B command batch, a 512 B settings message) still starts in
slot 0 and runs into slot 1's guard, as such writes ran into RF's turn before;
it is never stranded.

The plan assumes `turn_period_ms = 200`. Any other period keeps the heard-gap
rules below.

## When the grid is used ("locked")

A ground node writes in its slots only while all of these hold:

1. it has network time from its router, sampled within the last 2 s;
2. it heard an RF beacon with the *locked* flag within the last 30 s, and no
   beacon since that says *unlocked*;
3. it has not, in the last 5 s, dropped the lock because three AV-bay frames
   within 2 s ended later than 125 ms into a turn (RF's air was off the plan,
   for example RF restarted without time sync);
4. the slot rules are enabled: `GS_RADIO_SLOTS=1` (opt-in, see "Status").

Otherwise it uses the heard-gap rules that predate the grid (write after
hearing RF's air end; free-run after 1 s of silence). The 30 s hold is what lets
the ground nodes write in their slots through fades without hearing RF.

Slots apply to the GS's direct link and to a standby RRLS. While the GS relies
on the RRLS relay, and while an RRLS has taken over, both keep the earlier
rules (the relay forwards RF's whole burst in the gap). A standby RRLS writes
only its own frames and mesh control in slot 1; data it relays keeps its pacing.

## RF's beacon (wire format, new)

RF leads each turn with one UART **command** frame (sync `A6 5B`, the framing of
the LoRa scheduler's window updates) carrying 6 bytes:

| Byte | Value |
| --- | --- |
| 0–1 | `52 42` ("RB") |
| 2 | version `01` |
| 3 | turn sequence (network ms / 200, low byte) |
| 4 | flags: bit 0 turns follow the grid; bit 1 RF's flight state reads Aborted |
| 5 | RF's cached flight state (`FF` when none) |

RF sets bit 0 when its SEDSnet network time is valid with an error bound of at
most 4 ms. The GS and RRLS count the beacon as AV-bay air. Older ground
software logs it as a rejected command frame and otherwise ignores it.

## Abort on the radio

- **No out-of-turn write (slot rules on).** On the locked grid the first write of an operator
  Abort goes in the GS's next slot 0 (at most one turn, ≈ 7 ms later than the
  old out-of-turn write on average). Nothing else holds it there: no pacing,
  jitter or queue. Without a locked grid it goes at once, as before.
- **Repeated until confirmed.** The ABORT copy (with the station's owed
  FLIGHT_STATE=15 in the same write) goes in **every** slot 0 until the Abort is
  confirmed, with no 4.8 s cap. *Confirmed* means every AV-bay board (RF, FC,
  PB) reads Aborted in what the rocket reports over the radio (the operator
  Abort re-send's owed set is empty). The operator ends it explicitly by
  leaving Aborted (Reset); a recovery that takes over also ends it. Acknowledgements
  in the SDK do not end it. Automatic aborts keep the 4.8 s copy window.
- **The RRLS repeats it.** A standby RRLS that hears the GS's ABORT in slot 0
  repeats the same frame (same packet ID) in its slot 1 once per turn, while it
  has heard a GS copy within the last second and the AV bay does not show the
  Abort. When the GS stops (confirmed, or Reset) the RRLS stops within 1 s.
- **RF deduplicates.** Copies from the GS and the RRLS carry the same packet ID;
  RF forwards the first to CAN and drops the rest (RFBoard26).
- **RRLS operator Abort.** On the locked grid its first write waits for the
  RRLS's slot 1 like the GS's waits for slot 0, so it never collides with the
  GS's slot-0 copies.

Non-radio Abort paths (umbilical/CAN, the fill link, automatic aborts) are
unchanged.

## Join and leave

The RRLS's slot exists whether or not an RRLS is present; nobody else uses it.
An RRLS joins by locking the grid (network time plus one locked beacon) and
writing in slot 1; it leaves by going silent. The GS's slots do not change.

## Turning it on, and status

The slot rules are **off by default**. `GS_RADIO_SLOTS=1` in the GS and RRLS
process environment turns them on; without it a locked grid changes nothing on
the ground and the heard-gap rules apply, including the old out-of-turn first
Abort write. RF's grid lock and beacon are always on once RF has network time:
RF's turns still fall inside its earlier 60 ms burst window, so a ground node
with slots off behaves as before.

What applies in both modes: the operator Abort's ABORT copies repeat (in heard
gaps, or in slot 0) with no 4.8 s cap until the rocket confirms Aborted.

Why off: in the RFBoard26 full-bay network simulation (16 s, seven boards,
simulator built from this branch, RF with the grid and beacon) the station's
uplink with the slot rules on was too small for its managed-variable traffic.
With them on, four assertions failed: the managed-variable latency bound and
its reliable-delivery deadline, and the Flight Computer's GroundStation
underglow and buzzer 1-0-1 sequences (2 of 3 updates). With them off the
stage passes, as it does with this branch's dev base. A fixed worst-case plan
(RF air to 115 ms) leaves the station 120 + 49 B per turn where the heard gap
allowed up to 345 B. Before the default changes: re-plan the gap against
measured RF air ends (bench item 1), or place the slots after RF's heard burst
end when every ground node heard it, and re-run that simulation.

## Bench checklist (HITL, three RFD900x: GS, RRLS, rocket RF)

Run with all three on the bench at attenuator steps (clean, about 10 % and
30 % loss), the shipped profile (S5=0, S6=10, 64 kbit/s) and network time
from the GS.

1. **Slot timing.** Logic analyser on each modem's TX-enable (or RF power
   detector) and on the three host UART TX lines, with the GS host's network
   time on a GPIO pulse at every turn boundary. Over at least 10 minutes:
   RF UART writes start within 0–60 ms of the boundary and its air ends by
   115 ms at full AV-bay load; GS slot-0 air starts at or after 120 ms and
   ends by 154 ms; RRLS air within 145+14 … 189 ms; GS slot-2 air ends before
   RF's next air. No two transmitters overlap. Record the worst-case RF air
   end and modem setup jitter: they set `RF_AIR_END_MS` and the guards.
2. **Drift.** Repeat 1 with the RF board warm (HSI drift): RF's turn starts
   stay within ±4 ms of the GS boundary pulse for 10 minutes; the beacon's
   locked flag stays set (GS log has no "AV-bay air heard off the grid").
3. **Abort latency.** 50 operator Aborts at random times: time from the press
   to RF's CAN ABORT frame. Expect every first write in the next slot 0
   (≤ about 250 ms on a clean link), and no write outside slot 0.
4. **Abort repetition.** With RF's RX attenuated so it misses copies, check
   an ABORT copy in every slot 0 (and the RRLS's in slot 1) past 4.8 s, until
   RF, FC and PB read Aborted; then they stop (GS within a turn, RRLS within
   1 s). Reset during repetition stops them too. An automatic Abort still
   stops after 4.8 s.
5. **RRLS join/leave.** Power the RRLS on mid-run: its first HEALTH reaches the
   GS within one second of it locking the grid, with no GS loss; power it off:
   no GS write changes slot. During an RRLS takeover and while the GS relays
   through the RRLS, the heard-gap rules apply (GS log, slot GPIO quiet).
6. **CAN pacing.** On the gateway: RF's CAN output stays below 50 frames/s
   with Abort/command copies from GS and RRLS deduplicated (one CAN ABORT per
   packet ID), and the first copy of every command reaches CAN.
7. **No telemetry regression.** Compare AV-bay telemetry delivery and the
   GS→RF command round trip (p50/p99) against the heard-gap build
   (without `GS_RADIO_SLOTS=1`) on the same bench for 10 minutes each.
