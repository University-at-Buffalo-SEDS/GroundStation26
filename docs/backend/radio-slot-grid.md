# Radio slot grid (RFD900x ASYNC)

The AV-bay radio link (GS, RRLS and the rocket's RF board on one RFD900x ASYNC
network) shares the air in a fixed 200 ms turn locked to SEDSnet network time.
RF transmits first in each turn; the gap after its air is split into write
windows, so the GS and the RRLS never transmit at the same time as RF or as
each other, whether or not they heard RF's burst that turn. This implements
steps 2–5 of `reports/Custom RF frontend mesh design.md` Part A (task list A6).
The slot rules are **on by default** (see "Turning it off").

Code: `backend/src/comms/mac_policy.rs` (the radio-independent MAC policy: turn
plan and link metric), `backend/src/comms/slot_grid.rs` (the RFD backend:
windows, write cursor, clock, lock, beacon), `backend/src/comms/rfd_capacity.rs`
(`TurnGate::slot_gate`), Abort handling in `backend/src/comms/air_turn.rs`.
Tests: `slot_grid_tests.rs`, `mac_policy.rs`. RF side: RFBoard26
`docs/rfd900-air-budget.md`, `Core/Inc/radio_turn_grid.h`.

## The turn

| ms after the turn boundary | Who | What |
| --- | --- | --- |
| 0–60 | RF | starts UART writes (its burst, led by the beacon) |
| ≈15–115 | RF | on air |
| 106 → air ends by 173 | GS window | the Abort first (ABORT + FLIGHT_STATE=15), then routine frames: as many frames and modem packets as end on air by 173 (214 B in one packet) |
| 173 → air ends by 209 | GS, only with no RRLS heard | routine frames, in a modem packet of their own (339 B in one packet from 106; more as several packets, whose UART time overlaps the earlier air) |
| 164 → air ends by 205 | RRLS slot | HEALTH, mesh control, its repeat of the GS's Abort (88 B; the ABORT is 79–81 B) |
| 200 | next turn | |

The times are when a window opens for **writes** on the writer's network
clock. Inside its window a node may start a write at any time, as long as the
write still ends on air by the window's deadline. Each write is placed against
the air the node already wrote in this turn (`WindowCursor`): bytes that reach
the modem within S6 of the previous ones join its open packet; a later write is
a packet of its own that goes on air after the packets before it. Both readings
are bounded and the later end counts, so the bound holds whatever the modem
made of a write near the S6 boundary.

The RRLS's slot is last in the turn, after the GS's Abort copy (whose air ends
by about 149 ms): an RRLS that hears this turn's copy repeats it in the same
turn.

### Guard arithmetic

A write of `n` bytes checked at `t` is on air no earlier than `t + 14 ms`
(S6 10 ms + 4 ms minimum setup) and, into an idle modem, no later than

`t + 2 (check to first UART bit: 1 ms clock grain + host latency) + n/11.52 (UART) + 10 (S6) + 7 (setup, 4 + 3 ms jitter) + air(n)` ms,

with `air(n) = (n + 20·k)·8/64 + 7·(k − 1)` ms for `k = ⌈n/252⌉` modem packets
(20 B framing, SiK's 252 B packet limit). Each follower's network clock may be
4 ms off the GS (the time source): RF and the RRLS each. Neighbouring air spans
keep 1 ms more. So:

- the GS window's earliest air follows RF's latest: 115 + 4 + 1 = 120 → opens
  at 106;
- the RRLS's air ends before RF's next air (200 + 14 − 4 = 210, less 1, less
  its own clock error): 205 on its clock; 88 B fit from 164;
- the GS's air ends before the RRLS's earliest (164 + 14 − 4 − 1): 173;
- with no RRLS, before RF's next air: 209;
- the Abort pair (budget 120 B) still ends by 173 when checked at 126: until
  then an owed Abort goes before any other GS frame.

The plan is derived in `mac_policy::plan` from the radio's timing (`Phy`) and
the grid's error budgets (`Grid`). `window_guards_hold` and
`the_cursor_bounds_what_the_modem_puts_on_air` (random write runs through a
modem model with random host latency and setup jitter) check it. The Abort
pair is 112 B (ABORT 79 B + FLIGHT_STATE 33 B with envelope and UART header),
checked by `abort_pair_fits_the_station_window_and_the_abort_fits_the_rrls_slot`.

A write larger than the whole window (a 512 B settings message) may start at
the window's opening into an idle modem with no Abort owed; it runs past the
deadline, as such writes ran into RF's turn before the grid, rather than wait
forever.

The plan assumes `turn_period_ms = 200`. Any other period keeps the heard-gap
rules below.

### Using an absent RRLS's time

The GS runs its window on to 209 ms only while it has heard no RRLS frame for
10 s and owes no Abort, and never in every fifth turn (a *join turn*), so an
RRLS that starts up is heard within about a second. Air past 173 ms is always
in a modem packet of its own, so an RRLS the GS has not heard yet (a hidden
node) can cost the GS only that packet, never the frames that fit before 173.
While an Abort is owed the GS keeps to 173, so the RRLS's slot is always clear
for its Abort repeat.

## Why the earlier plan starved the GS's uplink

The first slot plan (d0d4f96, opt-in) gave the GS one write per slot: slot 0
at 106 ms (120 B), slot 2 at 176 ms (49 B), each in a 3 ms start window. The
turn-join rule kept 64 B in reserve, so after a first frame of more than 56 B
nothing joined slot 0, and no frame ever joined slot 2. Most GS frames
(46–73 B routing, time sync and managed-variable writes, 106–160 B bundles) did
not fit slot 2 at all, so they queued for the next slot 0. In the full-bay
simulation the GS wrote 1.3 frames per turn and carried 72 B per turn
(SLOTTRACE, 80 turns); a turn's slot 0 often held one 18 B frame. The
heard-gap rules it replaced write up to 345 B per turn. The managed-variable
writes (underglow and buzzer 1-0-1, 250 ms apart) then missed their 500 ms
bound and the third update of each sequence was lost in the queue.

The window plan removes the per-slot single write, the 3 ms start window and
the 64 B reserve (each write is checked against the window's deadline at the
time it starts), moves the RRLS's slot after the GS so the GS's time is one
span, and gives the GS the RRLS's time when no RRLS is heard.

## When the grid is used ("locked")

A ground node writes in its windows only while all of these hold:

1. it has network time from its router, sampled within the last 2 s;
2. it heard an RF beacon with the *locked* flag within the last 30 s, and no
   beacon since that says *unlocked*;
3. it has not, in the last 5 s, dropped the lock because three AV-bay frames
   within 2 s ended later than 125 ms into a turn (RF's air was off the plan,
   for example RF restarted without time sync);
4. the slot rules are on (the default; `GS_RADIO_SLOTS=0` turns them off).

Otherwise it uses the heard-gap rules that predate the grid (write after
hearing RF's air end; free-run after 1 s of silence). The 30 s hold is what lets
the ground nodes write in their windows through fades without hearing RF.

Windows apply to the GS's direct link and to a standby RRLS. While the GS relies
on the RRLS relay, and while an RRLS has taken over, both keep the earlier
rules (the relay forwards RF's whole burst in the gap). A standby RRLS writes
only its own frames and mesh control in its slot; data it relays keeps its
pacing.

## RF's beacon (wire format)

RF leads each turn with one UART **command** frame (sync `A6 5B`, the framing of
the LoRa scheduler's window updates) carrying 6 bytes:

| Byte | Value |
| --- | --- |
| 0–1 | `52 42` ("RB") |
| 2 | version `01` |
| 3 | turn sequence (network ms / 200, low byte) |
| 4 | flags: bit 0 turns follow the grid; bit 1 RF's flight state reads Aborted; bits 2–7 reserved (0) |
| 5 | RF's cached flight state (`FF` when none) |

RF sets bit 0 when its SEDSnet network time is valid with an error bound of at
most 4 ms. The GS and RRLS count the beacon as AV-bay air, and count the turn
sequence numbers they missed for the link metric below.

## Abort on the radio

- **No out-of-turn write.** On the locked grid the first write of an operator
  Abort goes in the GS's window: at once if pressed between 106 and 126 ms of
  a turn, otherwise at the next window's opening (≈ 7 ms later than the old
  out-of-turn write on average, and never on RF's air). Nothing else holds it:
  no pacing, jitter or queue, and no GS frame takes the window ahead of an
  owed Abort until 126 ms. With the slot rules on but the grid not yet locked,
  the first write takes the GS's next heard gap after RF's air instead of
  going out of turn; with RF silent for 1 s (no turns) it goes at once.
- **Repeated until confirmed.** The ABORT copy (with the station's owed
  FLIGHT_STATE=15 in the same write) goes in **every** turn's window until the
  Abort is confirmed, with no 4.8 s cap and no turns skipped. *Confirmed* means
  every AV-bay board (RF, FC, PB) reads Aborted in what the rocket reports over
  the radio (the operator Abort re-send's owed set is empty). The operator ends
  it explicitly by leaving Aborted (Reset); a recovery that takes over also
  ends it. Acknowledgements in the SDK do not end it. Automatic aborts keep the
  4.8 s copy window. The Abort readback queries follow the copy in the same
  window (the first plan left every fourth slot 0 to them).
- **One Abort per window.** The SDK's own re-send of an ABORT that the window
  already carried this turn (first write or copy: the same packet ID) is
  complete without a second write; a held re-send would have stalled the
  GS's whole uplink behind it.
- **The RRLS repeats it.** A standby RRLS that hears the GS's ABORT repeats the
  same frame (same packet ID) in its slot once per turn, in the same turn when
  it heard that turn's copy, while it has heard a GS copy within the last
  second and the AV bay does not show the Abort. When the GS stops (confirmed,
  or Reset) the RRLS stops within 1 s.
- **RF deduplicates.** Copies from the GS and the RRLS carry the same packet ID;
  RF forwards the first to CAN and drops the rest (RFBoard26).
- **RRLS operator Abort.** On the locked grid its first write waits for the
  RRLS's slot like the GS's waits for its window, so it never collides with the
  GS's copies.

Non-radio Abort paths (umbilical/CAN, the fill link, automatic aborts) are
unchanged.

## Join and leave

An RRLS joins by locking the grid (network time plus one locked RF beacon:
it writes nothing before it has heard RF's grid) and writing in its slot; it
leaves by going silent. The GS keeps the RRLS's slot clear from the first RRLS
frame it hears until 10 s after the last one; join turns guarantee it hears a
new RRLS within about a second.

## Link metric and link statistics

RF's beacon is a free per-turn probe: each ground node counts the turn
sequence numbers it missed and keeps RF's delivery ratio to it (exponentially
weighted over 32 turns, about 6 s). The expected transmissions per delivered
frame is ETX = 1 / delivery, and a frame's airtime cost is its air time × ETX
(`mac_policy::LinkMetric`). Once a second the GS gives its router the radio
side's airtime-aware cost (the write-to-air-end time of a 100 B frame × ETX)
through SEDSnet's `note_side_link_probe_sample`, so route selection weighs the
radio by airtime. `GET /api/radio/link_stats` reports it under `mesh`
(see [radio link statistics](radio-link-stats.md)): the plan, whether an RRLS
is heard, RF's beacon delivery, ETX and the airtime cost of 100 B.

## MAC policy (radio-independent)

`mac_policy.rs` holds what does not depend on the radio: the turn plan
(`plan(Phy, Grid)`) and the link metric. A radio backend is a `Phy` value:
`RFD900X_ASYNC` today (a transparent modem behind a UART: UART time, serial
break, TX setup, framing, packet limit). A packet radio the host loads over SPI
(the planned Semtech LR2021 front end with an STM32H735) is another `Phy`:
no UART time and no serial break, its own air rate, framing and TX ramp; the
plan, the window cursor and the metric need no change, and the window grows by
the UART and S6 time it no longer spends. RF's side of the plan (the 200 ms
period, its 60 ms write window, its latest air end and the beacon) is mirrored
in RFBoard26 `radio_turn_grid.h` / `radio.c`; an LR2021 RF board would take
the same numbers from its own `Phy`.

## Which Wi-Fi mesh practices apply

| 802.11s / mesh practice | Here | Why |
| --- | --- | --- |
| Contention-free reserved airtime for critical traffic (MCCA, TDMA) | **Adopted.** The grid itself; the Abort leads the GS window every turn until confirmed, and no other GS frame precedes an owed Abort | ASYNC modems that transmit together lose both packets (bench: 97–99 %); only a schedule keeps the Abort off RF's air |
| Demand-based allocation / reuse of unused reservations | **Adopted.** Windows carry as many frames as fit (not one per slot); the GS uses the RRLS's time when no RRLS is heard | the first plan's fixed single writes starved the GS's uplink (see above) |
| Hidden-node avoidance | **Adopted, schedule-based.** Every node follows the rocket-locked grid whether or not it hears the others; an RRLS writes only after hearing RF's grid; join turns; GS air in the RRLS's time is a packet of its own | the RRLS and the GS may not hear each other; a shared clock avoids the hidden-node collisions that carrier sense cannot |
| Airtime link metric (HWMP airtime, ETX) | **Adopted.** ETX from RF's per-turn beacons, airtime cost fed to SEDSnet route selection and shown in link statistics | the beacon is a probe that costs no extra air |
| Beacons / neighbour discovery | **Partly.** RF's beacon carries the grid state, its Abort state and a sequence number (the probe). Who-heard-whom is not on the air yet: bits 2–7 of the beacon flags are reserved for it (bit 2: RF heard the GS last turn; bit 3: RF heard the RRLS) | it needs RF to classify each received frame by sender; designed, not built |
| Duplicate suppression | **Adopted at RF** (one CAN copy per packet ID within 1 s; RFBoard26) and in the GS (one Abort per window). Relay-side dedupe keeps to SEDSnet's own origin-based recent-ID check; the RRLS relay is the hook for SEDSnet's all-packet dedupe when it ships | copies of one Abort arrive from the GS and the RRLS by design |
| Controlled flooding / relay only what is missing | **Not yet.** The RRLS relays only when the GS asked for the relay (not blind re-broadcast), and its Abort repeat stops once the AV bay shows the Abort or the GS stops; it does not yet relay only what the GS reports missing | needs a missed-frame report from the GS; designed for the custom radio, where the RRLS has its own receive diversity |
| CSMA/CA (listen before talk, random backoff) | **Not adopted** | the RFD's ASYNC mode is a transparent modem: the host cannot sense the carrier, and the modem's own LBT does not stop two ~45 ms air packets that start within its sense time. Backoff spreads collisions; it does not prevent them, and an Abort cannot wait out random backoffs |
| RTS/CTS | **Not adopted** | a handshake costs two extra air packets (≥ 2 × 14 ms setup + framing) per exchange on a link whose packets take 15–45 ms; on a fixed three-node network the grid gives the same protection for nothing |

## Turning it off

The slot rules are on by default. `GS_RADIO_SLOTS=0` (or `off`, `false`, `no`)
in the GS and RRLS process environment turns them off as a fallback: a locked
grid then changes nothing on the ground and the heard-gap rules apply,
including the first Abort write out of turn. RF's grid lock and beacon are
always on once RF has network time: RF's turns fall inside its earlier 60 ms
burst window, so a ground node with the rules off behaves as before.

What applies in both modes: the operator Abort's ABORT copies repeat (in heard
gaps, or in the GS window) with no 4.8 s cap until the rocket confirms
Aborted.

## Results

### Full-bay simulation (RFBoard26 network stage, 16 s, seven boards)

Simulator built from the GS commit with SEDSnet 9.0.0 (the boards' version;
a GS on 8.1.0 against 9.0.0 boards fails on wire format, `Unpack("reliable
header flags")`), RFBoard26 dev a4f29d5 and the boards' dev. Two board-side
probe limits that fail on that dev independently of the GS were relaxed for
these runs: FC `queue_errors` (1 from the fifth sample) and Valve
`data_acq_stack_remaining` (716 B against 1024; the same with the first plan
and with the slot rules off).

| GS | station writes per turn | B per turn | managed-variable rounds (ms, bound 500) | network assertions |
| --- | --- | --- | --- | --- |
| first plan (d0d4f96, rules on) | 1.9 | 110 | round 2 missed (501) | 4 failed (as reported: latency bound, reliable deadline, FC underglow and buzzer 1-0-1) |
| window plan | 2.6 | 147 | 196 / 174 / 449; 209 / 207 / 111; 470 / 251 / 426; 393 / 426 / 401 | passed in 4 of 9 runs |
| window plan, `GS_RADIO_SLOTS=0` | – | – | 30 / 414 / 85; 46 / 189 / 201; 47 / 407 | passed in 2 of 3 runs |

Every failed run with the window plan stopped the same way: the harness
waits for all reliable traffic to drain before a managed-variable round, and
the station's background BOARD_RECOVERY_REQUEST status queries to AB, GB and
DAQ (fill-link boards, over the Pico, not the radio) went unanswered until
their retries ran out, back to back, so round 2 or 3 never started within
the 16 s. The same unanswered queries stall the drain for 6–11 s with the
slot rules off and with the first plan. On the radio, RF received about as
many frames as the station wrote (209 against 210 writes in a traced run).


### Air model (`rf-mesh/windows_sim.py`, after mac_sim.py, 4000 Aborts and commands per channel, one hour of downlink)

Abort latency from the press to its end on air at RF; command RTT to the
AV bay's ACK heard. A = heard-gap rules (out-of-turn first Abort), AI = the
first slot plan, AW = the window plan; 0 = no RRLS; AW1 = AW with the RRLS
slot before the station (the same-turn repeat off).

| channel | scheme | Abort p50 / p99 / max ms | undelivered | command RTT p50 / p99 ms | downlink delivered | longest gap | gaps > 1 s /h |
| --- | --- | --- | --- | --- | --- | --- | --- |
| bench 1 % | A | 254 / 364 / 560 | 0 | 418 / 705 | 99.0 % | 400 | 0 |
| | AI | 143 / 245 / 445 | 0 | 310 / 585 | 99.0 % | 400 | 0 |
| | AW | 123 / 223 / 274 | 0 | 254 / 552 | 99.0 % | 400 | 0 |
| | AW0 | 123 / 225 / 411 | 0 | 254 / 517 | 99.0 % | 600 | 0 |
| flight 5 % + fades | A | 266 / 2718 / 4664 | 0.07 % | 444 / 3684 | 86.8 % | 4400 | 129 |
| | AI | 158 / 1594 / 3792 | 0 | 333 / 3325 | 86.8 % | 5000 | 118 |
| | AW | 134 / 1058 / 3788 | 0 | 275 / 3468 | 86.6 % | 5000 | 127 |
| | AW1 | 139 / 1722 / 4622 | 0 | 275 / 3148 | 86.6 % | 4800 | 129 |
| | AW0 | 138 / 1905 / 5582 | 0 | 275 / 3110 | 86.7 % | 4800 | 127 |
| harsh 20 % + fades | A | 304 / 4320 / 4823 | 2.88 % | 681 / 9212 | 61.9 % | 10800 | 315 |
| | AI | 206 / 2795 / 5588 | 0 | 490 / 8366 | 61.6 % | 10200 | 306 |
| | AW | 169 / 2219 / 6904 | 0 | 415 / 7835 | 61.8 % | 8400 | 320 |
| | AW1 | 189 / 2808 / 5371 | 0 | 397 / 8252 | 61.7 % | 10000 | 319 |
| | AW0 | 192 / 5403 / 8550 | 0 | 412 / 7781 | 61.3 % | 9000 | 330 |

The downlink is RF's and does not change with the ground plan. The same-turn
RRLS repeat (AW against AW1) cuts the Abort's p99 by 30–40 % on fading
channels.

Station uplink (its own traffic queued and packed per turn under each plan;
a managed-variable write's wait to air, p50 / p99 ms, and the largest
backlog):

| channel | heard-gap | first plan | window, RRLS present | window, no RRLS |
| --- | --- | --- | --- | --- |
| bench | 137 / 348, 422 B | 339 / 725, 454 B | 138 / 371, 337 B | 115 / 214, 294 B |
| flight | 165 / 2933, 2.7 kB | 738 / 7007, 4.0 kB | 169 / 2783, 2.0 kB | 132 / 2196, 1.8 kB |
| harsh | 476 / 11000, 9.5 kB | grows without bound (375 kB) | 643 / 15841, 9.7 kB | 203 / 8160, 6.4 kB |

The first plan's uplink does not keep up on a lossy link; the window plan
matches the heard-gap rules with an RRLS present and beats them without
one. With an RRLS present on the harsh channel its p99 is worse than the
heard-gap rules' (214 B per turn against up to 345 B).

## Bench checklist (HITL, three RFD900x: GS, RRLS, rocket RF)

Run with all three on the bench at attenuator steps (clean, about 10 % and
30 % loss), the shipped profile (S5=0, S6=10, 64 kbit/s) and network time
from the GS. The slot rules are on (default) unless a step says otherwise.

1. **Window timing.** Logic analyser on each modem's TX-enable (or RF power
   detector) and on the three host UART TX lines, with the GS host's network
   time on a GPIO pulse at every turn boundary. Over at least 10 minutes:
   RF UART writes start within 0–60 ms of the boundary and its air ends by
   115 ms at full AV-bay load; GS air starts at or after 120 ms and ends by
   173 ms (by 209 ms with the RRLS powered off for 10 s); RRLS air within
   174 … 209 ms on the GS's clock; no two transmitters overlap. Record the
   worst-case RF air end, the modem setup jitter and the host check-to-UART
   latency: they set `RF_AIR_END_MS`, `TX_SETUP_*` and `WRITE_LATENCY_MS`.
2. **Several frames per window.** At full uplink load (managed-variable
   writes, discovery, a settings push): the GS writes several frames per turn
   (UART trace), none of its air past its deadline; with the RRLS off, a
   second modem packet after 173 ms in four of five turns and none in the
   fifth (join turn).
3. **Drift.** Repeat 1 with the RF board warm (HSI drift): RF's turn starts
   stay within ±4 ms of the GS boundary pulse for 10 minutes; the beacon's
   locked flag stays set (GS log has no "AV-bay air heard off the grid").
4. **Abort latency.** 50 operator Aborts at random times: time from the press
   to RF's CAN ABORT frame. Expect every first write in the GS window (≤ about
   250 ms on a clean link), none outside it, and no GS frame ahead of it in
   that window.
5. **Abort repetition.** With RF's RX attenuated so it misses copies, check
   an ABORT copy in every turn's window (and the RRLS's in its slot, in the
   same turn as the GS copy it heard) past 4.8 s, until RF, FC and PB read
   Aborted; then they stop (GS within a turn, RRLS within 1 s). Reset during
   repetition stops them too. An automatic Abort still stops after 4.8 s. The
   GS keeps to 173 ms throughout.
6. **RRLS join/leave.** With the GS using the RRLS's time (RRLS off for 10 s),
   power the RRLS on: the GS log shows "an RRLS is heard" within about a
   second of the RRLS locking the grid, and GS air past 173 ms stops; no GS
   packet that ends by 173 ms is lost meanwhile. Power it off: 10 s later the
   GS uses the time again. During an RRLS takeover and while the GS relays
   through the RRLS, the heard-gap rules apply (GS log, window GPIO quiet).
7. **Hidden RRLS.** Attenuate GS↔RRLS only (both still reach RF): the GS's
   packets that end by 173 ms are never lost to RRLS air; only its packets
   past 173 ms may be, until a join turn lets the GS hear the RRLS.
8. **Link metric.** At each attenuator step, `GET /api/radio/link_stats`
   `mesh.rf_beacon_delivery` tracks the modem's own receive counters
   (`ATI7` read) within a few percent, and `rf_link_etx` rises with loss.
9. **CAN pacing.** On the gateway: RF's CAN output stays below 50 frames/s
   with Abort/command copies from GS and RRLS deduplicated (one CAN ABORT per
   packet ID), and the first copy of every command reaches CAN.
10. **No telemetry regression, and the fallback.** Compare AV-bay telemetry
    delivery, the GS→RF command round trip (p50/p99) and managed-variable
    latency against the heard-gap rules (`GS_RADIO_SLOTS=0`) on the same bench
    for 10 minutes each.
