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
Tests: `slot_grid_tests.rs`, `mac_policy.rs`,
`telemetry_task/abort_slot_budget_tests.rs` (the Abort's real size). RF side: RFBoard26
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
That check packs a 27 B reason without the router's origin field and with
small varints; the real worst case is larger (next section).

### Abort size against the budgets (known gap)

Admission into a safety slot (`TurnGate::safety_slot_open`, and the Abort
bypass in `uart_send.rs` / `uart_recovery.rs`) checks the budget constants
(`abort_bytes`: `ABORT_PAIR_BYTES` = 120 B for the GS, `RRLS_SLOT_BYTES` =
88 B for the RRLS), not the length of the write, and the write goes out whole.
`telemetry_task/abort_slot_budget_tests.rs` measures every ABORT form through
a real router with the GS's AV-bay radio side options (origin stamped,
reliable header as that side configures it), sent by the GS and by the RRLS:
the operator's untimed Stop (header 0 and with its A20 header stamp) and known-UTC Stop, both automatic reasons
("Safety Task Abort Command Issued", "Tank overpressure abort"), a reason at
the 96 B cap (`MAX_ABORT_PAYLOAD_BYTES`, including a cut inside a multi-byte
character) and the command path; and the Aborted FLIGHT_STATE (15). The
per-packet fields are then taken at their widest: u64 timestamp, time epoch
65534, nonce 65535, a stamped origin, and all 8 other SEDS nodes frozen as
end-to-end recipients in the wire contract (8 B each; the test bay has one
peer, the FC). The reliable header stays as the radio side sends it: the
contract declares it, but the side runs no hop sequencing, so it is the flags
byte alone. Each frame is wrapped as the writer wraps it: RR envelope
(self-checked +1 B, CRC form +5 B) and UART header (+4 B).

Recorded 2026-12-29 (SEDSnet 11.0.0); write = RR envelope + UART header,
"worst" with the widest fields above. GS and RRLS senders give the same write
sizes (an RRLS's automatic ABORT carries sender GS and goes out with its
origin unstamped, 2 B shorter on the wire).

"Measured" counts the packet nonce at 2 B whatever the frame carried. SEDSnet
takes a packet's nonce from one process-wide counter (1..=16383; none when
the timestamp is newer than every packet the process made before), so its
width in a test depends on how many packets the process made first (test
order, other tests, timing): 1 B for 1..=127, 2 B above, absent for a fresh
stamp. Measured as carried, the same frame came out 1 B smaller on one machine
than on another. The worst figures take the nonce at 3 B and never depended
on it. Every other measured varint is as sent (the wall-clock timestamp of an
automatic ABORT is 6 B for any clock from 1971 to 2109).

| Frame | SDK frame (B) | Payload (B) | Write, measured: self-checked / CRC (B) | Write, worst: self-checked / CRC (B) |
| --- | --- | --- | --- | --- |
| Manual Stop, untimed, header 0 (no cohort proof, or an RRLS) | 81 | 21 | 86 / 90 | 155 / 159 |
| Manual Stop, untimed, header stamped (A20; key limit 2^47 − 1 ms, epoch 65534) | 90 | 21 | 95 / 99 | 155 / 159 |
| Manual Stop, known UTC (i64::MAX ms, epoch 65534) | 93 | 22 | 98 / 102 | 156 / 160 |
| Automatic, "Safety Task Abort Command Issued" | 114–116 | 51 | 119–121 / 123–125 | 185 / 189 |
| Automatic, "Tank overpressure abort" | 105–107 | 42 | 110–112 / 114–116 | 176 / 180 |
| Automatic, reason cut at the 96 B cap | 159–161 | 96 | 164–166 / 168–170 | 230 / 234 |
| Automatic, cap cut inside a 4-byte character (93 B) | 156–158 | 93 | 161–163 / 165–167 | 227 / 231 |
| Command path ("Manual Abort Command Issued", no contract, unstamped) | 78 | 27 | 83 / 87 | 93 / 97 |
| FLIGHT_STATE = 15 (i64::MAX ms, epoch 65534) | 51 | 1 | 56 / 60 | 114 / 118 |

The untimed Stop's A20 header stamp ([abort-confirmation.md](../abort-confirmation.md)) makes its frame up to 9 B larger than with header 0 (timestamp 1 B to 7 B, time epoch 0 B to 3 B), and about 5 B with today's UTC and a small epoch. It stays smaller than the known-UTC Stop. The worst figures do not change: they already count a u64 timestamp and the largest epoch. Neither do the largest ABORT, the pair or the pad records below, which an automatic reason at the 96 B cap sets.

Against the budgets (write span = `slot_grid::write_span_us`, the formula
`mac_policy` plans with):

| Write | Bytes | Budget | Span | Checked at | Air ends by | Deadline |
| --- | --- | --- | --- | --- | --- | --- |
| Worst ABORT (RRLS repeat) | 234 | 88 (`RRLS_SLOT_BYTES`) | 71.1 ms | 164 ms | 235.1 ms | 205 ms |
| Largest measured ABORT | 170 | 88 | 57.5 ms | 164 ms | 221.5 ms | 205 ms |
| Worst Abort pair | 352 | 120 (`ABORT_PAIR_BYTES`) | 105.6 ms | 126 ms (`ABORT_LATEST_OPEN_MS`) | 231.6 ms | 173 ms |
| Largest measured pair (CRC) | 230 | 120 | 70.2 ms | 126 ms | 196.2 ms | 173 ms |
| Budgets themselves | 88 / 120 | | 40.1 / 46.9 ms | 164 / 126 ms | 204.1 / 172.9 ms | 205 / 173 ms |

Even the smallest real ABORT write (83 B, the command path) is only just
inside the RRLS's 88 B; every contract-carrying ABORT is over it, and every
real pair is over 120 B. Under the current plan an over-budget Abort written
at the latest check runs past its deadline into the next node's air.

#### Design case: the real vehicle topology

The all-8-recipients figures above are a theoretical bound. Which recipients
an ABORT actually freezes is decided by SEDSnet 11.0.0 when the frame is
first queued (`router/tx_retry.rs` → `expected_end_to_end_destinations_locked`
in `router/e2e_destinations.rs`): across every live side (the AV-bay radio
side and the umbilical side alike, not only the radio side), the boards whose
own endpoints best overlap the ABORT's endpoints, leaving out the endpoints
the station handles itself (GROUND_STATION, ABORT, FLIGHT_STATE). Of
`ABORT_ENDPOINTS` that leaves FLIGHT_CONTROLLER, VALVE_BOARD, ACTUATOR_BOARD
and SD_CARD, so the FC, VB, AB and DAQ tie and are all frozen (RF, PB and GB
host none of them). One contract rides on every side, so on the pad the radio
frame carries the umbilical boards' 8 B hashes too. The Aborted FLIGHT_STATE
is a managed variable: it freezes one owner per segment router announcing
it (RF on the radio side, GB on the umbilical side, and an RRLS heard on the
radio side).

| Case | ABORT recipients | ABORT frame (B) | FLIGHT_STATE owners | FLIGHT_STATE frame (B) |
| --- | --- | --- | --- | --- |
| In flight (umbilical routes expired) | 1 (FC) | 161 (169 widest varints) | 1–2 | 51–59 (53–61) |
| Pad, umbilical up (design case) | 4 (FC, VB, AB, DAQ) | 185 (193 widest varints) | 2–3 | 59–67 (up to 69) |

The pad pair is 254–272 B on link version 1 (self-checked envelope + UART
header each; 256–274 B as link version 2 counts it, 1 B RR marker + 5 B
header each). The widest pad ABORT (193 B) is over the radio side's 192 B
frame limit (`RADIO_SIDE_MAX_FRAME_BYTES`), where SEDSnet would send it in
chunks; with measured varints it fits with 7 B to spare.
`abort_pad_case_is_recorded` records these figures (the measured frames with
the contract widened to 4 ABORT recipients and 3 FLIGHT_STATE owners, the
nonce pinned at 2 B as above), so they hold on every machine and in any test
order.

What an over-budget Abort does today (link version 1): admission checks the
budget, not the length, so the write is sent whole and never held; written at
the latest check it ends past the deadline:

| Case | Pair (B) | Ends, written at 126 ms | Past the 173 ms deadline | RRLS repeat (B) | Ends, written at 164 ms (deadline 205) |
| --- | --- | --- | --- | --- | --- |
| In flight | 222–230 | 194.5–196.2 ms | 21–23 ms | 166 | 220.7 ms |
| Pad, umbilical up | 254–262 | 210.8–212.5 ms | 38–40 ms | 190 | 225.7 ms |
| Pad, widest varints | 272 | 214.6 ms | 42 ms | 198 | 227.4 ms |

A pair checked earlier ends on time if its check is no later than about
103 ms (in flight) or 86 ms (pad). The run-time check below logs each late
one.

`abort_worst_case_is_recorded` asserts the all-8 worst-case values, so any change
to the frame (either way) fails it until the record (the test's constants and
this section) is updated. `abort_worst_case_fits_the_slot_budgets` is the
assertion the turn-plan redesign turns on: worst-case ABORT ≤
`RRLS_SLOT_BYTES` and worst-case pair ≤ `ABORT_PAIR_BYTES`, each ending on air
by its deadline when checked at its latest Abort check (RRLS from 164 ms by
205 ms, GS pair from `ABORT_LATEST_OPEN_MS` by 173 ms). It is `#[ignore]`d
until then (`cargo test abort_worst_case_fits -- --ignored` shows the gap).

At run time the writers check every safety-slot write's actual length (the
whole UART write) against `abort_bytes(owner)` after it is written and the
writer's lock is released (`slot_grid::note_safety_write`). A longer write is
counted (`slot_grid::over_budget_writes`) and logged at error level with its
size, budget, owner, write span and whether its air still ends by the
window's deadline; the first one and then at most one line per 10 s
(`OVER_BUDGET_LOG_EVERY_MS`), with the running count. It is diagnostic only:
what is written, and when, is unchanged. The count is not yet a field of the
radio link statistics route (that would change the served contract); the log
line carries it.

A write larger than the whole window (a 512 B settings message) may start at
the window's opening into an idle modem with no Abort owed; it runs past the
deadline, as such writes ran into RF's turn before the grid, rather than wait
forever.

The plan assumes `turn_period_ms = 200`. Any other period keeps the heard-gap
rules below. (Link version 2, below, has its own plan for 250 ms.)

That oversize exception exists in link version 1 only. Version 2 refuses such
a write and logs it (next section).

### Using an absent RRLS's time

The GS runs its window on to 209 ms only while it has heard no RRLS frame for
10 s and owes no Abort, and never in every fifth turn (a *join turn*), so an
RRLS that starts up is heard within about a second. Air past 173 ms is always
in a modem packet of its own, so an RRLS the GS has not heard yet (a hidden
node) can cost the GS only that packet, never the frames that fit before 173.
While an Abort is owed the GS keeps to 173, so the RRLS's slot is always clear
for its Abort repeat.

## Link version 2

The first part of the content-agnostic radio link (design note
`docs/design/radio-link-classes.md` on branch `gs-radio-agnostic-design`,
revision 8, rows L7, L10, A2–A5 and A9) is in the GS and the RRLS behind a
switch: the RFD profile's `transport.link_version`. **Version 1 is the
default** and everything above describes it. Version 2 needs the RF board on
the same version (the whole stack is updated together; there is no mixed
mode), so it is selected only with the profile
`config/radio/rfd-async-64k-link-v2.json` (`GS_RADIO_PROFILE`, or the link's
`rfd_profile`). That profile has the deployed modem registers and
`turn_period_ms = 250`; the profile check refuses version 2 with any other
turn period, and with a modem other than the one the slot plan's air-time
model assumes (115200 baud, 64 kbit/s air, 10 ms serial break, no broadcast
retries). Only that profile's exact twin of the shipped profile (same fields
but the name, the link version and the turn period) counts as the embedded
default. `GET /api/radio/link_stats` reports `mesh.link_version`.

The framing follows the link version on the AV-bay radio link (the port the
profile was selected for) whether or not an RRLS mesh is attached to it:
with `GS_RRLS_ROLE=off` the radio link still speaks framing v2 under a
version 2 profile. Every other serial link keeps version 1.

### The 250 ms turn

`mac_policy::plan` with period 250, a 200 B RRLS slot and a 248 B Abort pair
budget (`slot_grid::PLAN_V2`; same radio timing and error budgets as above):

| ms after the turn boundary | Who | What |
| --- | --- | --- |
| 0–60 | RF | starts UART writes (pinned at an absolute 60 ms, not a share of the period) |
| ≈15–115 | RF | on air |
| 106 → air ends by 200 | GS window | the Abort first, then routine frames (297 B in one write from 106) |
| 200 → air ends by 259 | GS, only with no RRLS heard | routine frames, in a modem packet of their own (531 B in one write from 106); every fourth turn is a join turn |
| 191 → air ends by 255 | RRLS slot | HEALTH, mesh control, its repeat of the GS's Abort (200 B) |
| 260 | RF's next air (250 + 14 − 4) | |

- The largest radio-side ABORT pair is 247 B with its two 5 B headers
  (a 192 B ABORT and a 45 B FLIGHT_STATE=15): it fits the 248 B budget from
  125 ms, the latest check at which an owed Abort keeps the window to itself.
  A real pair (about 183 B with the 96 B reason limit) has until 139 ms by
  its actual size.
- The RRLS's slot holds a 156 B ABORT repeat (the real ABORT's bound), and a
  GS copy ending by 200 ms leaves the RRLS's opening clear, so the same-turn
  repeat works for a real pair (A5).
- The link metric's memory is 26 turns (6.5 s), the turn sequence in RF's
  beacon is network ms / 250, and the declared link estimate follows the
  plan (1188 B/s with an RRLS heard).
- Timers tied to the turn keep their share of it: the extra FLIGHT_STATE=15
  copies of an Abort are due 138 and 275 ms after its write (110 and 220 ms
  on the 200 ms turn: the next turn's window and the one after), and RR
  mesh control alone waits at most 313 ms for the station's turn (250 ms,
  1.25 turns, on version 1), so it still bounds only a turn that never
  comes; HEALTH stays at most 500 + 313 ms apart inside its 2 s leases.

### Actual-size admission

- **Abort-critical writes** (the station's ABORT and its FLIGHT_STATE=15, its
  copies, the RRLS's repeat, a mesh write carrying an ABORT) go while their
  actual UART-framed bytes still end on air by the shared deadline, not only
  while the budget would (`TurnGate::safety_slot_open_for`). A write that no
  longer fits waits for the next window (`WouldBlock`); none ends past its
  deadline (A4). The other ground node's air stays clear.
- **No oversize exception.** A write that no window of the link can carry
  even when started at its opening into an idle modem (station: 297 B, or
  531 B with no RRLS heard; RRLS: 200 B) is dropped instead of running past
  its deadline: the writer answers `slot_grid::SizeRefused`, logs it once at
  error level and counts it once in `mesh.size_refusals`
  (`TurnGate::slot_write_impossible`, `slot_grid::note_size_refusal`); the
  radio worker releases its owners and moves on to the next frame, it is
  never retried. A mesh write of that size (an RRLS's 256 B command proxy
  against its 200 B slot) leaves the mesh queue the same way, counted as
  dropped. Today's station writes are far smaller (compact bundles 160 B,
  command batches 192 B, radio frames 192 B), so the plan's budgets say
  this never happens.
- **An Abort-critical write is never refused for size, and never held for
  ever.** Its size is bounded below both windows at compile time: the
  largest one-frame ABORT (`slot_grid::V2_ABORT_WRITE_MAX_BYTES`, 198 B: the
  radio side's largest 192 B frame, the counted RR marker and the header)
  within the RRLS's 200 B, and the largest pair
  (`V2_ABORT_PAIR_MAX_BYTES`, 284 B: that ABORT and a FLIGHT_STATE=15 of up
  to 80 B, which covers the 69 B frame with 3 managed owners) within the
  station's 297 B up to the shared deadline; that covers the real
  topology's k = 4 pair with the umbilical up (274 B,
  `V2_K4_ABORT_PAIR_BYTES`). Should one ever be larger than its window, it
  is not refused: it is admitted by the 248 B budget early in the window
  (up to 125 ms) and runs late, as on version 1, logged at error level when
  it is written (`slot_grid::note_late_abort_write`). An Abort pair larger
  than its budget but within the window is sent by its actual size (a
  manual ABORT always goes through); it just loses the reservation's
  guarantee and waits for a check at which it fits.
- An RRLS operator's manual Abort travels as a command-proxy request in
  HOST_CONTROL (`command_proxy::is_abort_request_unchecked`). It is an
  Abort-carrying mesh write: never dropped for size. With an actor name
  longer than 49 B it is larger than the RRLS's 200 B slot (215 B with the
  longest, 64 B, `MAX_ABORT_REQUEST_WIRE` 205 B plus the 5 B CRC envelope
  and the header), so it then starts at the slot's opening into an idle
  modem and runs late, logged (`note_late_abort_write`). Its turn handling
  is otherwise unchanged.
- A chunked ABORT (one larger than the radio side's 192 B frame) is not
  Abort-critical in admission: its chunks are not SEDSnet packets
  (`air_turn::abort_critical_id` finds no packet id), so they go as
  ordinary frames, as on version 1. The station caps the ABORT reason
  (`MAX_ABORT_PAYLOAD_BYTES`) so that no ABORT is chunked.
- The ABORT gap copies the writer sends unasked are still checked against
  the 248 B budget rather than their actual size: conservative (they start
  no later than an actual-size check would let them), so left as is.

### Framing v2

Every frame on the radio link has a 5 B header (`comms/link_frame_v2.rs`):

| Byte | Value |
| --- | --- |
| 0 | sync0: `B5` SEDSnet frame, `B6` link-own frame, `B7` ASCII |
| 1 | sync1 `0 1 0 E r n n n`: E end of turn, r reserved (0), nnn link node (0 RF, 1 GS, 2 RRLS, 3–7 mesh) |
| 2–3 | u16 LE: bits 0–10 length (1–2047), 11–12 link class (0 Normal, 1 Bulk, 2 Control, 3 Safety), 13 relay repeat, 14–15 reserved (0) |
| 4 | CRC-8 over bytes 0–3: polynomial 0x07, initial value 0, no reflection, no final XOR (CRC-8/SMBUS, check value `F4` for "123456789") |

The payload follows and carries its own CRC32: a SEDSnet frame in B5, a
link-own message in B6 (an RR envelope, or a message ending in its CRC32-LE
such as the beacon).

- **Station writes go without the RR envelope** (answer 10): a SEDSnet frame
  the GS or RRLS writes as itself is the bare frame in B5 from its node. The
  header replaces version 1's 4 B header and the 1 B RR marker, so the frame
  costs the same bytes on the air. The RR envelope stays only inside B6
  frames: mesh control, relays (kinds 1–4) and the RRLS's own kinds; a
  station write whose payload has no CRC of its own keeps the CRC-form
  envelope, in B6.
- **Receive.** A frame needs a valid header (sync, fixed bits, length,
  CRC-8) and a valid payload CRC32. Bytes before a valid header are dropped.
  A frame whose payload fails loses one byte, and as in version 1 nothing
  inside its remaining bytes is taken for a header unless the whole frame
  found there is valid (they are payload of a damaged frame; a false header
  there could swallow the next real frame). An incomplete frame waits as in
  version 1 and then loses one byte. Known limit: a real frame that starts
  inside the failed span and is still incomplete can lose its start to a
  header-shaped run in its tail (one lost frame, recovered by the reliable
  retries); waiting on every undecided candidate there would let a false
  header hold a real ABORT behind it for up to 2047 B. B5 from RF
  is a plain data frame for the router; B5 from a ground node is that node's
  own write and reaches the mesh in the self-checked envelope version 1
  carried it in, so the RRLS's relay and repeat rules are unchanged in this
  stage. A beacon from any node but RF is dropped.
- **Not yet.** This stage writes link class Normal on every frame, never sets
  the relay-repeat bit and never sets E: the link classes and the
  relay-repeat bit come from SEDSnet 12.0's per-frame link hints, and E with
  free yields (YIELD frames, early starts, RF's tail). Receivers ignore those
  fields now. The legacy LoRa "RS" window frames are not sent.
- **Byte accounting.** The writers count a frame as its version 1 body plus
  5 B, which over-counts a bare station write by its former 1 B marker:
  admission errs on the safe side.

### Beacon v2

RF leads each 250 ms turn with a B6 frame from node 0 carrying 10 bytes:

| Byte | Value |
| --- | --- |
| 0–1 | `52 42` ("RB") |
| 2 | version `02` |
| 3 | turn sequence (network ms / 250, low byte) |
| 4 | flags: bit 0 turns follow the grid; bit 1 a radio profile commit is pending (LR2021; ignored here); bits 2–7 reserved (0) |
| 5 | bitmap of the link nodes RF hears (bit n = node n) |
| 6–9 | CRC32-LE (IEEE, as the RR envelope) of bytes 0–5 |

It carries no flight state and no Aborted flag (L10, A9): nothing may stop
the station's Abort repeats from the beacon. A version 2 link takes only
version 2 beacons, and only from link-own frames (B6): a SEDSnet frame (B5)
is never taken for one. A version 1 link takes only version 1 beacons.

### RF board changes it needs

Version 2 works only with an RF build that implements the same: framing v2
(header, CRC-8 check, node ids, B5 station frames without the RR envelope,
B6 for the RR envelope and its own link messages), beacon v2 in B6, the
250 ms turn with the burst pinned at an absolute 60 ms of writes and its air
done by 115 ms, no "RS" frames, and the profile's `link_version` field. The
list is kept with the RF work (RFBoard26 `docs/rfd900-air-budget.md`).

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
  4.8 s copy window. Once PILOT has opened (the VB's PILOT-open report or the FC
  in flight, in a Launch this station admitted) every copy is dropped and
  none is scheduled again, also for a new ABORT pressed after it (each board
  gets it once; see docs/abort-confirmation.md). The Abort readback queries follow the copy in the same
  window (the first plan left every fourth slot 0 to them).
- **One Abort per window.** The SDK's own re-send of an ABORT that the window
  already carried this turn (first write or copy: the same packet ID) is
  complete without a second write; a held re-send would have stalled the
  GS's whole uplink behind it.
- **The RRLS repeats it.** A standby RRLS that hears the GS's ABORT repeats the
  same frame (same packet ID) in its slot once per turn, in the same turn when
  it heard that turn's copy, while it has heard a GS copy within the last
  second and the AV bay does not show the Abort. When the GS stops (confirmed,
  or Reset) the RRLS stops within 1 s. Once PILOT has opened (the RRLS hears the
  same VB and FC reports; it counts them only for a Launch it admitted, as
  after a takeover) it drops the repeat at once and repeats nothing more.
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
(`mac_policy::LinkMetric`). The radio side's declared link estimate (SEDSnet
9 `set_side_link_estimate`) comes from this plan, not from fixed slot sizes:
the bytes one write into an idle modem at the window's opening carries per
turn (214 B with an RRLS heard; 339 B to 209 ms in four of five turns
without one), divided by ETX, and as one-way latency the mean wait of a
frame queued at a random moment for a check at which a 100 B write still
fits ((P − W)² / 2P for a usable window of W ms per period P) plus that
write's span to the end of its air, plus one turn per expected
retransmission (`slot_grid::window_link_estimate`, `link_estimate`):

| plan | rate | latency |
| --- | --- | --- |
| RRLS heard (window to 173 ms) | 1070 B/s | 120 ms |
| no RRLS for 10 s (to 209 ms, every fifth turn to 173 ms) | 1570 B/s | 97 ms |

The GS declares it at start (no RRLS heard yet) and again, checked once a
second, whenever the plan changes or ETX moves by more than 10 %.
`GET /api/radio/link_stats` reports under `mesh` (see
[radio link statistics](radio-link-stats.md)): the plan, whether an RRLS is
heard, RF's beacon delivery, ETX, the airtime cost of 100 B, the declared
estimate (`link_estimate_bytes_per_s`, `link_estimate_latency_us`) and the
FEC counters (`fec`, below).

## FEC in the window budget

SEDSnet 9 packet FEC runs on the radio side with `FecParams::RADIO`: one XOR
repair per block of two frames (k = 2, r = 1), a partial block closes after
400 ms, adaptive. A repair is the block's longest frame plus 14 B (2 B length,
two 2 B tags, 4 B head, 4 B CRC) and rebuilds either frame of its block. On a
compact-bundle side the router protects nothing itself; the writers do.

**Station (`comms::radio_fec`).**

- Every ordinary write on the locked grid is protected once it is on the
  wire: a compact bundle or a single SDK frame. Not protected: Abort-critical
  writes (ABORT, its FLIGHT_STATE=15, the Abort copies, an RRLS repeat),
  receipt and command-contract writes, writes carrying a time sync frame
  (repair bytes behind it in the same modem packet would move its air past
  the transmit-complete stamp the time sync path model uses), and anything
  off the grid.
- The repairs a write completes are held for that turn only. At the end of
  the window (within 12 ms of the latest check at which the held repairs, as
  one write, still end on air by the window's deadline) the writer also
  closes an overdue partial block (`fec_flush_side`, not forced) and writes
  the held and overdue repairs in one UART write, as many as fit
  (`TurnGate::repair_fits`):
  - the write ends on air by the window's deadline, placed by the
    `WindowCursor` behind everything written in the turn (repairs have no
    oversize exception);
  - no Abort is owed and unwritten in this turn;
  - it never closes the safety slot: if the Abort pair still fitted behind
    what was written, it still fits behind the repairs;
  - the ordinary pacing would take a write now, and the UART is free.

  The rest are dropped and counted; a repair is never carried into a later
  turn. Data always takes the window first.
- The repair bytes are written, so the window cursor, the air-share pacing
  and the simulated wire charge them like any write: they bypass SEDSnet's
  backlog model, not the window's budget.

**RF (RFBoard26 `radio.c`).** RF protects the frames of its ordinary DMA
batches and sends the repairs in the same turn only while they fit RF's
remaining turn bytes and air budget; at the end of its write window it
closes an overdue block the same way. Repairs that do not fit are dropped.

**Adaptive.** Each sender adapts on the loss it measures of its peer's
frames (from blocks whose repair arrived): below 2 % it stops repairs (a
probe repair at most every 8 blocks and 1 s keeps the peer measuring), at
3 % it resumes. On a clean link both ends settle at no repairs but probes.
Station repairs matter for RF's adaptation: with the station sending none,
RF never measures the uplink and keeps repairing on a clean link.

**Air model** (`rf-mesh/fec_sim.py`, 20 channel hours per case, AW plan;
per-air-packet loss; downlink per RF data frame):

| profile | FEC | Abort p50 / p99 / p99.9 ms | MV write p50 / p99 ms | downlink % | gaps > 1 s per hour |
| --- | --- | --- | --- | --- | --- |
| bench | off | 143 / 259 / 402 | 175 / 554 | 98.7 | 0 |
| bench | on (repairs at window end) | same as off | about the same as off | 98.7 | 0 |
| flight | off | 157 / 1643 / 3828 | 196 / 2873 | 84.6 | 138 |
| flight | on, repairs right behind their frames | 158 / 1810 / 3892 | 218 / 2944 | 85.0 | 136 |
| flight | on (repairs at window end) | same as off | 196 / 2873 | 86.0 | 134 |
| harsh | off | 206 / 5702 / 8397 | 356 / 9230 | 56.2 | 342 |
| harsh | on, repairs right behind their frames | 208 / 5811 / 9305 | 480 / 10048 | 59.0 | 340 |
| harsh | on (repairs at window end) | same as off | 346 / 9226 | 59.1 | about 340 |

FEC never delays the Abort and never left one undelivered; it adds 1–3
points of downlink under loss and does not shorten fades (gaps > 1 s barely
change). The cost is RF's air: on a clean link probes take about 9 % of RF's
air bytes, under heavy loss repairs about a third. The station's repairs
rarely fit a 214 B window after its data and the safety-slot rule: thousands
per hour are dropped, which the counters show and which is harmless. Writing
repairs right behind the frames they protect (the first design) cost the
station's managed-variable writes 22–124 ms at p50 for no more gain, so the
station writes them at the window's end. A longer probe interval for the
radio would cut RF's clean-link cost (SEDSnet `FEC_PROBE_INTERVAL_MS`, a
library constant).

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


Read-only status queries (BOARD_RECOVERY_REQUEST, operation 0) are now
admitted as ordinary frames, not at control capacity: in later traced runs
background queries to the AV bay waited 7–8 s for the control loans
(bucket_wait_ms 7302 and 8502), and the ordered query stream held every
other board's query behind them. RECOVER, RESYNC and RESET_ANY keep the
control path; an Abort's readback query keeps its critical turn; the
poller still asks no new AV-bay query while one is pending in the SDK.

**With packet FEC** (simulator dev f7652fe on the v0.4.18 base, RFBoard26
d16f72f with radio FEC, the other boards' dev including ActuatorBoard26
2d07d4f): with the station at 07c2ec4 (FEC and the query change) four
network stages passed, 4 of 4, and one diagnostic run passed every
assertion except a deliberate one that prints the station's FEC trace:
grid locked, 42 station frames protected, 28 repairs emitted, 14 written
and 14 dropped at the window's end (no room), 50 of RF's repairs received
and 6 frames rebuilt from them, measured loss 60 ‰, no unrecoverable block.
RF wrote 45–52 repairs and dropped 3–8 per 16 s run. The declared estimate
read 1570 B/s and 97 ms (no RRLS in the bay). With the station at the FEC
commit before the query change, the RFBoard26 test suite (9 stages) and four
network stages passed on the same simulator and boards (5 of 5), and 3 of 4
on the older simulator and boards; that failure was the drain stall above
(flight state unconverged on every board, fill-link boards included).

That unconverged flight state was the harness, not the boards. A round that
missed its 500 ms bound (or a drain that stalled before one) ended the
managed-variable sequence, so the last `1` of `1,0,1` was never sent and
every board stayed on round 2's `0`; the boards' update counters stopped at
round 2 in those runs. The station now reports the miss (the latency
assertions still fail), follows the late round until it settles
(`validation_delivery.rs`), and sends the remaining rounds, so the boards
converge regardless.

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
11. **FEC repair counters.** At each attenuator step, read
    `GET /api/radio/link_stats` `mesh.fec` over 10 minutes: on the clean
    step `active_repairs` 0 after the first minute and `repairs_written`
    growing only by probes (at most one per 8 blocks and second); at about
    10 % loss `active_repairs` 1, `recovered_frames` and RF's counterparts
    (RF FEC debug counters) rising, `unrecoverable_blocks` small. Compare
    `loss_permille` with the GS modem's own receive counters (`ATI7` before
    and after the run) and with `rf_beacon_delivery`; record
    `repairs_skipped`. On the logic analyser every repair write ends by the
    window's deadline and never precedes an owed Abort copy in its turn;
    repeat steps 4 and 5 with FEC on: the same Abort latency.
