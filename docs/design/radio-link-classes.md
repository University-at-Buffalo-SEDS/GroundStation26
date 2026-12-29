# Content-agnostic radio link: design and implementation plan

Status: **implementation plan, revision 6**: reviews of revisions 4 and 5,
plus the msg558 FEC analysis. The mapping is in Appendix E, and the questions
for Rylan are in section 14.

- Rylan answered the design questions in msg555 and msg556 (mapping in
  Appendix D).
- **Every Launch-path item (L1–L15) and ABORT-timing item (A1–A23) still
  needs Rylan's individual yes before code**, except A20, which is approved.
  Each row is marked.
- Nothing is implemented, built or flashed.

Companion documents:

- [`lr2021-rf-driver-plan.md`](lr2021-rf-driver-plan.md): the discussion
  framework for the new LR2021 boards.
- [`lr2021-meeting-summary.md`](lr2021-meeting-summary.md): a one-page
  summary.

Revision 3 of this note (commit 0e267d08) has the full derivations behind the
tables kept here.

Read at:

- GroundStation26 `origin/dev` f07c1e0e;
- RFBoard26 `origin/dev` 61af977;
- SEDSnet `origin/main` 6b8f12a (11.0.0), plus the uncommitted 12.0
  batch-levels work in `wt-sedsnet-latency` (design note
  `docs/design/batch-levels.md`, revision 4);
- the PQ design (`sedsnet-pq-crypto` f94f57c);
- the board repositories, for the VB/AB ABORT path and the class
  declarations.

All examples are synthetic. Every number is worked out by hand from the code's
formulas. None comes from a build.

---

## 0. Summary

**The radio link stops reading SEDSnet content.**

- **The radio driver schedules the air, and nothing else.** That covers the
  GS writer, the RRLS writer and RF's `radio.c`.
  - It decides when to transmit, and packs whole frames into air packets.
  - It asks SEDSnet for "the next frame of at most N bytes" through a
    **pull API**.
  - It never classifies, reorders, de-dups, thins or repeats by content.
- **SEDSnet owns** order, priority, batching, reliability, de-dup and
  re-origination.
  - It stays generic: per-type behaviour comes from **declared properties**.
  - Those properties are **learned from the network schema at run time**, so
    the configuration file may be partial or absent (section 3.2).
  - All of this goes into **SEDSnet 12.0**, together with batch levels. There
    is no separate 13.0.
- **The application owns policy**, which is the ABORT stop decision and the
  Pilot rule. Station command repeats now **stop at the ack, with no safety
  exceptions** (section 6).

**Turn plan (approved):**

- 250 ms period;
- RF's burst pinned at 60 ms of write, with its air done by 115 ms;
- station window 106 → 200 ms, with a 248 B ABORT-pair budget;
- RRLS slot 191 → 255 ms, 200 B.

**Free yields (approved).**

- An idle node hands over early, and spare time at the end goes to RF as a
  tail.
- RF downlink is about +36 % over the fixed 250 ms plan when the ground is
  light, about +9 % over today. Under full ground load it is −20 % against
  today.
- The cost, stated plainly:
  - **worst wait for the first ABORT copy about 330 ms; first copy on air
    ≤ 391 ms** for a real-size pair (≤ 404 ms at the budget);
  - **mean first copy about 185 ms** with an idle ground;
  - **Launch first copy ≤ 369 ms**;
  - **RF's receipt wait ≤ 280 ms**.

**Bounds under loss** (section 11).

- The 99 % ABORT delivery time depends on the retransmit cadence. Rylan's
  station-wide 500 ms (answer 6) gives 5.4 s at 50 % loss, against 1.46 s
  today.
- A per-type "retransmit once per link window" for ABORT, which is still
  SEDSnet delivery and stops at the ack, gives 2.4 s. It partly reverses
  answer 6 for ABORT, so it is **Rylan's explicit choice** (A6).
- **FEC (11.1–11.5).** Today FEC never covers ABORT, Launch or receipts. With
  content-agnostic FEC covering them, the 500 ms figures at 5–20 % raw loss
  become 0.6–1.5 s, and 3.7 s at 50 %. Burst fades get no help from FEC.

---

## 1. Rules

1. **No decoding in the radio.**
   - No radio or link component decodes SEDSnet types or payloads. That
     covers the GS radio driver, slot grid, turn scheduler, RRLS relay and RF
     queue.
   - The driver schedules frames on the air, and pulls whatever SEDSnet
     hands it.
2. **SEDSnet stays generic.** No application names in the library. The
   application declares per-type properties, and SEDSnet learns undeclared
   ones from the network.
3. **The whole stack updates together.** Breaking wire changes are allowed.
4. **Launch frozen.** Every change is listed in sections 9 and 10, for
   Rylan's yes. The rules that stand:
   - a manual abort always goes through;
   - no automatic abort after launch;
   - no needless repeats: SEDSnet delivery first, resend only after it gave
     up or the board was away, stop at the ack;
   - no ABORT repeats after Pilot is due;
   - a lost client never aborts;
   - link loss: AB closes at once; VB after 10 s or at once on continuity
     loss.
5. **The ABORT stop decision lives in the GS application** (msg556).
   - It is driven by SEDSnet acks and board status, never by the radio
     driver or by beacon content.
   - **Today those inputs are forgeable with crypto off.** Three plaintext
     FLIGHT_STATE = 15 frames from RF, FC and PB can stop all repeats, and an
     ack can be forged the same way.
   - Rylan accepts this until the PQ critical-type MAC lands. **Dependency:**
     the PQ plan's authenticated receipts and board status (PQ 14.3/14.4).
6. **Throughput and latency first.** Uplink as fast as the air allows, pack
   frames, and hand the channel back early.

---

## 2. What reads content today

Appendix A lists GS items G1–G28, and Appendix B lists RF items R1–R13, each
with file, line and replacement. In short:

- **The GS driver**
  - identifies ABORT and FLIGHT_STATE = 15 by peeking or unpacking frames;
  - builds copies, bursts, stops and the pair write around them;
  - lanes frames by type;
  - classifies heard air by source address.
- **The RRLS** decodes the station's ABORT to repeat it, and orders its relay
  queue by type.
- **RF**
  - ranks, replaces, evicts and thins by type;
  - parses ACK payloads;
  - de-dups RX by type and CRC;
  - carries FLIGHT_STATE in its beacon.

**Defects in today's plan** (by hand; fail-first tests in Stage 3):

- **The budgets are out of date.** The pair is budgeted at 120 B and the
  RRLS at 88 B, but the 96 B reason allows a real ABORT of about 150 B (bound
  156 B) and a real pair of about 183 B (bound 205 B).
- **Pair overrun.** A real pair admitted at 126 ms ends at 186.3 ms, into the
  RRLS slot.
- **RRLS overrun.** An RRLS repeat of a 156 B ABORT from 164 ms ends at
  218.5 ms, into RF's next burst at 210 ms.
- **The oversize-write exception** (`rfd_capacity` `fits`) lets a write run
  past its deadline by design.

---

## 3. SEDSnet 12.0 additions (folded into the batch-levels release)

Each feature is gated, so boards pay only for what they use. **The FC enables
no link feature.** Its only change is the property lookup and class order,
which are table reads with no extra per-packet cost (gate in Stage 1).

### 3.1 Declared properties replace the hard-coded names

| Today (11.0) | 12.0: declared per type, learned by discovery |
|---|---|
| `forwarded_receipts.rs:355,376`: ABORT never force-completed | `never_force_complete` |
| `reliable_timeouts.rs:292`: ABORT exhaustion reported | `exhaustion_reported` |
| `routing_api.rs:298`: ABORT routed to every known side when unrouted | `route_to_all_known_sides_when_unrouted` |
| `config/shared.rs:73-76`, `batch_tx.rs:119`: ABORT, COMMAND, `*_COMMAND` and priority ≥ 128 never batched | max wait 0 (`BATCH_MAX_WAIT_IMMEDIATE`) by declaration |
| (new) | `critical` (the PQ critical-type flag), scheduling class, link class, `relay_repeat_allowed`, `timing_sensitive`, `retransmit_each_window` (A6 option) |

### 3.2 Discovered schema: an optional configuration file (answer 14)

**The idea.** The configuration file is optional or partial. Nodes learn
types and their properties from the network schema at run time.

**Owners declare.**

- The node that defines a type declares its properties and checks them. For
  ABORT that is the GS application, which runs `require_batch_max_wait_zero`
  plus a new `require_properties(type, set)`.
- The check is the application's. The library holds no names.

**Others inherit.** Schema snapshot v4 already carries max waits. 12.0
extends each type entry with the property bits, the scheduling class and the
link class.

- **Merge rules (review H-A).** Only the max wait merges by "smaller
  wins", as in batch levels.
- **Privileged properties are never taken from the network.** These are
  urgent classes (< 0), the Safety link class, `critical`,
  `relay_repeat_allowed`, `never_force_complete`, `exhaustion_reported` and
  `route_to_all…`. A node uses them only from:
  - (a) its own **local declarations** (compiled in, or from its own
    configuration), checked against a generic per-node **local allow-list**
    of types that may carry them; or
  - (b) once the PQ critical-type MAC lands, from the type's **owner**, with
    the snapshot entry authenticated by the owner's key.
- **Why.** Without this rule, one forged (crypto off), stale or mistyped
  snapshot could declare a high-rate type at −2. It would tie with ABORT on
  every board, including the FC, and with the urgent-burst exemption it would
  starve lower bands, HEARTBEAT included. Pre-launch, VB's 10 s link-loss
  abort and AB's close would then fire: an automatic ABORT caused by data
  traffic.
- **Other forgeries the rule blocks:**
  - a forged `critical` on HEARTBEAT would drop unauthenticated heartbeats;
  - a forged `relay_repeat_allowed` would make the RRLS repeat bulk.
- **Learned properties expire** when the owner's schema entry is withdrawn or
  not refreshed. That undoes a bad merge without a restart.
- **Learned values apply from the next packet.**
- **Answer 15 still holds.** Every board declares ABORT −2 and the −1 types
  locally (they already set −1 today). What the network fills in is max
  waits and non-privileged properties, so the configuration file can still
  be partial.

**Unknown types, before a node has learned the schema:**

- the frame is forwarded by its header (destination endpoints and
  addresses), never dropped for being unknown;
- it is scheduled at the **default level**: never held longer than the
  default max wait (50 ms when batching is on; boards build with batching
  off, so 0);
- it gets the data class, link class Normal, priority 0 and
  `ReliableMode::None` (`embedded_query.rs:279-290`);
- nothing waits on a property the node does not know. **But reliability and
  priority do come from schema metadata** (`is_reliable_type` →
  `config::message_delivery_meta`, `message_meta.rs:272-280`).

**ABORT before discovery completes** (path GS → radio → RF → CAN →
VB/AB/FC/PB):

- **The GS is the owner.** It sends with the full declaration: urgent, Safety
  link class, immediate.
- **Relays and consumers keep the essentials compiled in** (review M-B).
  - Every node that relays or acts on ABORT, FLIGHT_STATE, FLIGHT_COMMAND,
    VALVE_COMMAND or ACTUATOR_COMMAND (RF, gateway, VB, AB, FC, PB) compiles
    in each type's **name, payload layout, reliable mode and class**.
  - The reason: a node without that metadata treats the frame as unknown, at
    priority 0 and with no reliable handling. A consumer in that state sends
    no end-to-end receipt, so stop-at-the-ack never fires and the GS keeps
    re-originating.
  - A relay in that state queues it at priority 0 behind data, and
    `MAX_PRIORITY_BURST` serves the oldest lowest-priority item, so no
    "8 frames" bound holds.
  - This matters most when a board reboots mid-operation.
- **So ABORT handling never depends on discovery.**
  - The type id is the deterministic hashed id of the name
    (`0x10000 | fnv`, `schema_identity.rs:75`).
  - Each board checks its compiled essentials with `require_properties` at
    start-up.
  - Discovery adds only non-privileged properties.
- **What is optional is the rest of the configuration.** Types a node only
  forwards and does not act on can be omitted. They are forwarded as unknown
  at the default level, with no reliable handling at that hop: the end
  points handle reliability.

### 3.3 Scheduling class (answer 15: all boards)

- **Order.** Inside the urgent band, the lower class goes first.
- **Declarations.** ABORT −2, and FLIGHT_STATE, FLIGHT_COMMAND,
  VALVE_COMMAND and ACTUATOR_COMMAND −1.
  - **Declared locally on all seven routers** (GS, RRLS, RF, gateway, VB,
    AB, FC, PB). Classes are privileged properties (3.2): never taken from
    the network, only from local declarations or, once PQ lands, the
    authenticated owner.
  - Today ABORT and FLIGHT_COMMAND are −1 on RF, gateway, VB
    (`telemetry.c:610-611`), AB (`567-568`), PB (`224-225`) and FC
    (`410-411`).
- **"ABORT beats an old Launch" then holds on every board.**
- **The urgent band is exempt from `MAX_PRIORITY_BURST`**
  (`queue_items.rs:395-399`) on all boards, so ABORTs propagate as fast as
  possible.
  - Lower bands cannot starve: urgent traffic is a few types, and each is
    stopped at its ack.

| Type | class | link class | max wait | other |
|---|---|---|---|---|
| ABORT | −2 | Safety | 0 | never_force_complete, exhaustion_reported, route_to_all…, critical, relay_repeat_allowed, (A6 option) retransmit_each_window |
| FLIGHT_STATE, FLIGHT/VALVE/ACTUATOR_COMMAND | −1 | Control | 0 | critical where the PQ plan says so |
| receipts, time sync, discovery | 0 | Control | 0 | time sync: timing_sensitive |
| HEARTBEAT | data | Normal | 0 | latest_value |
| GPS, telemetry | data | Normal / Bulk | per level | |

### 3.4 Link hints, send options, delivery events

**`LinkHints` (1 B per pulled frame)**, derived from declarations and send
options, never from the payload:

- link class (2 bits);
- relay_repeat;
- timing_sensitive;
- retransmission.

**`SendOptions`:**

- a per-send link class override (the Abort readback queries);
- `companion_of`, which pulls the companion right after its leader in the
  same write;
- `force_side`, which replaces the GS raw injector;
- `relay_repeat`.

**There is no "repeat every window" option any more** (answer 5).

**Re-origination, on Exhausted only (answer 13).**

- When a reliable send marked `exhaustion_reported` exhausts, SEDSnet can
  re-originate it if the application asks. It takes a new origin and
  reliable sequence.
- **It keeps the original header stamp** (time_epoch + timestamp). This also
  covers ABORTs without a meaningful timestamp (RRLS Stop, invalid stamps,
  the text path), because the key is the header stamp itself.
- This is "resend after SEDSnet gave up", so it is within the rules.
- The 256-originations trigger is dropped.

**Delivery events** (Rust, C, Python): `Delivered{handle, owner}`,
`AllOwnersAcked`, `Exhausted`. These drive the application's stop at the ack.

**Rate-limited re-receipts.** A duplicate dropped by anti-replay is
re-receipted at most once per R. R is under half the shortest sender
retransmit interval on that side: station 500 ms → R ≤ 250 ms; boards 200 ms
→ R ≤ 100 ms; default 90 ms. **With the A6 per-window option, R ≤ 125 ms on
the radio side** (half of about 250 ms).
- With free yields, two station windows can be as close as about 76 ms, so
  "R under half the interval" cannot always hold for per-window retransmits.
- The cost is an occasional extra retransmit, which is absorbed by
  anti-replay.

**One copy per window.** A retransmit of a packet already written in this
link window is absorbed: it counts as this window's write, not as delivery.

**No retransmit while the original is unpulled.**

### 3.5 The pull API

```rust
let side = router.add_side_pull("radio", RouterSideOptions { max_frame_bytes: 192, .. });
router.link_begin_window(side, LinkWindow { id: turn_seq, budget_bytes, deadline_ms });
router.link_pull(side, max_bytes, now_ms, PullMode::Due | PullMode::Opportunistic) -> Option<PulledFrame>;
router.link_pull_batch(side, max_bytes, max_frames, now_ms, mode, &mut out) -> usize;
router.link_ready(side, now_ms) -> LinkReady;           // due bytes, next due, highest class
router.link_report(side, handle, LinkOutcome::OnAir{tx_complete_us} | Refused | Lost);
async fn link_pull_wait(&self, side, max_bytes) -> PulledFrame;   // std
```

C: `seds_router_link_pull(r, side, buf, cap, max_bytes, now_ms, mode, &hints, &handle)`
returns the length; 0 means nothing fits.

**Rules:**

- **Order.** Class, then schema priority, then age.
- **Size.** It returns the first frame in that order that fits. A head frame
  that is too big is pinned for the next window.
- **No starvation.** Every frame is ≤ 192 B, and every window holds more
  than that, so nothing starves.
- **Refused** frames keep their place.

### 3.6 Anti-replay replaces the radio de-dup

The origin epoch and sequence, in a window of 512 entries embedded, replace
RF's type/CRC filter (R12). The stale-drop risk for long repeats is handled
by re-origination on Exhausted (3.4).

- Each copy is less than one reliable span past its origination: 500 ms × 10
  = 5 s at the station.
- So the stale drop needs more than 512 station originations within 5 s,
  over 100 per second. The station logs loudly above 50 per second.

### 3.7 Feature gates

| Feature | Who enables it |
|---|---|
| `link-pull`, `link-hints` | GS, RRLS, RF board, LR2021 boards |
| `link-pull-async` | GS, RRLS |
| `delivery-events`, `reoriginate` | GS, RRLS, boards that need stop-at-the-ack |
| `schema-properties` (property bits, discovery merge, unknown-type defaults) | all nodes (core) |

**RAM estimates:**

- property table about 4 B per type;
- delivery ring 8 × 16 B = 128 B;
- RF's staging shrinks from 12 slots / 2056 B to 2 staged writes, about
  520 B. That figure is staging only: **net RAM, including SEDSnet's queue on
  the radio side, is to be measured** (Stage 4 gate).

---

## 4. The link layer

### 4.1 Framing v2 (answers 9, 10)

```
byte 0  sync0: B5 SEDSnet frame | B6 link-own frame | B7 ASCII
byte 1  sync1: 0 1 0 E r n n n      E = end of turn, nnn = link node id (0 RF/root, 1 GS, 2 RRLS, 3..7 mesh)
byte 2-3 u16 LE: bits 0-10 length (1..2047), 11-12 link class, 13 relay repeat, 14-15 reserved
byte 4  CRC-8 (poly 0x07) over bytes 0-3
payload the SEDSnet frame (B5) or link-own message (B6), with its own CRC32
```

- **The header is 5 B.** It replaces `[sync0 sync1][len]` plus the 1 B RR
  marker, so a station frame stays the same size.
- **Station direct writes are unwrapped.** The RR envelope lives only inside
  B6 frames: mesh control, relay kinds 1–4, and the RRLS's own kinds, which
  become SEDSnet types later (answer 11; a follow-up).
- **The legacy LoRa "RS" frames are removed.**

### 4.2 Pull loop and packing

- On each check the driver computes the room left before the window's
  deadline, using exact RFD timing.
- It pulls a batch up to `min(room, MTU − header)` and writes it as one UART
  write, which becomes one RFD air packet (≤ 252 B).
- **Placement:**
  - Safety frames end by the shared deadline;
  - air past the shared deadline goes in a modem packet of its own;
  - **no write ever ends after its deadline**;
  - an impossible frame is refused and logged loudly.
- The oversize exception is removed.

### 4.3 RRLS relay and repeat without decoding

- **Relay.** The relay queue orders frames by the header's link class, then
  age.
- **Repeat.** The RRLS repeats once each heard station frame that has the
  relay-repeat bit, in its slot. This is a relay for diversity, not a
  resend.
  - The station sets the bit on every ABORT transmission and retransmission
    until its ack.
  - The RRLS application cancels on Pilot.
- **Egress.** "Safety class for 10 s after the RRLS operator's Abort"
  replaces the ABORT-only egress window.

### 4.4 Beacon v2 (answer 8)

- The beacon is `52 42 02 seq flags table`, sent as a B6 frame from node 0.
- `flags`: locked, and profile-commit pending (LR2021).
- `table`: a bitmap of the nodes RF hears.
- **FLIGHT_STATE and the Aborted flag are removed.** Nothing may stop ABORT
  repeats from the beacon (rule 5).

---

## 5. Turn plan

### 5.1 Frame sizes

| Item | Bytes |
|---|---|
| largest single radio-side ABORT frame | 192 |
| its v2 header | 5 |
| FLIGHT_STATE=15 frame (bound) | 45 |
| its v2 header | 5 |
| **pair** | **247** (1 B under the 248 B budget) |

The real ABORT, with a 96 B reason (answer 3: the limit stays), is about
150 B (bound 156 B). The real pair is about 185 B with the CRC-8 headers.

### 5.2 The envelope

`mac_policy::plan` with period 250, RRLS budget 200 B and pair budget 248 B:

| Quantity | Today (200, 88, 120) | New (250, 200, 248) |
|---|---|---|
| RF's next air | 210 | **260** |
| station window | 106 → 173 | **106 → 200** (no RRLS: → 259) |
| latest open for an owed pair | 126 | **125** (139 for a real pair) |
| RRLS slot | 164 → 205 | **191 → 255** |
| capacity: station write / alone / RRLS | 214 / 339 / 92 B | **297 / 531 / 200 B** |

Other constants:

- `JOIN_TURN_EVERY` goes to 4;
- the beacon latest time is an absolute 40 ms;
- `RF_WRITE_WINDOW_MS` is an absolute 60 ms;
- `LINK_METRIC_EWMA_TURNS` goes to 26.

The span arithmetic is in Appendix C.

### 5.3 Free yields (answer 2)

- **E bit.** A node sets E on its last frame. A node with nothing due sends a
  YIELD (`59 01 seq next backlog`; 5 B payload, 10 B with the header,
  3.7 ms of air on the RFD).
- **Early start.** A successor starts early on a positively heard E or YIELD
  for this turn, when the `next` field agrees with its own table, and it
  still ends by its fixed deadline.
- **RF may end its turn early** (answer 16).
- **Tail.** After the last ground phase's E or YIELD, RF may send a tail
  ending by 255 ms.
- **After a node's E or YIELD, it sends nothing more this turn.** There is no
  safety re-entry: that was revision 3's rule, and Rylan chose free yields
  instead.
- **Safe by construction.**
  - No deadlock: every phase has a fixed fallback start.
  - No double transmit: an early start needs a heard end for this turn, and
    nobody passes its fixed deadline.
  - A lost yield costs only the early start.
- **A node's own fixed phase never depends on beacon membership.** Free-run
  lasts 30 s and the heard-gap fallback starts after 1 s, as today.
- **Skipping another node** needs this turn's beacon omitting it, plus 10 s
  of not hearing it. Extra mesh members stop on the first beacon that omits
  them.
- **Collision trade-off (same as today).** The RF tail and the station's
  "alone" extension may run over an RRLS that has not been heard for 10 s
  but is still using its fixed phase (an RRLS that hears others but is not
  heard). Today's station alone rule has the same trade-off. It is bounded by
  the 10 s hold, and the RRLS's frames are lost only while nobody hears them
  anyway.

**Bounds with free yields:**

- **Earliest early start.** RF's beacon alone spans about 25 ms, so the
  station can start at about 26 ms.
- **Worst wait.** The station yields at 26 ms, and an ABORT is queued just
  after. It waits until the next turn's station start, at worst the fixed
  356 ms when RF is busy. **Wait ≤ 330 ms.**
- **First copy on air:** ≤ 330 + 60.7 = 391 ms (real pair); ≤ 330 + 74 =
  404 ms (budget).
- **Mean first copy:** about P/2 + span ≈ 125 + 60 = 185 ms with an idle
  ground, and 94 + 60 = 154 ms with a busy ground (no early yields).
- **Launch** (about 80 B, span 38.4 ms): first copy ≤ 330 + 38.4 = 369 ms
  (today 238 ms).
- **RF receipt** (RF ends early, then a receipt arrives): it waits for RF's
  next burst, ≤ 250 ms + span(40) ≈ 280 ms (today about 170 ms: a receipt that
  misses RF's 60 ms write window waits for the next burst; +110 ms).
- **HEARTBEAT.** The latency spread is ≤ 330 + 30 = 360 ms. After m losses
  the gap is ≤ (m + 1)·500 + 360, and m = 4 gives 2860 ms < 3000. **A 3 s
  timeout still needs 5 consecutive losses.**
- **The same-turn RRLS repeat** happens when the station's copy ends before
  the RRLS's start.

**Capacity, RF downlink:**

- fixed 250 ms plan: 2764 B/s (−20 % against today's 3455);
- with the tail when the ground is light: about 943 B per turn, 3772 B/s
  (+36 % over the fixed plan, +9 % over today; an estimate to measure).

**Station uplink:** 1188 B/s with an RRLS, 1890 B/s without (+11 % and +20 %
over today), plus early-start gains.

### 5.4 N nodes

- **On the RFD, N ≤ 3** (RF, GS, RRLS). Each extra safety-capable ground
  phase costs about 73 ms of period.
- **Larger meshes** are for the LR2021 boards.
- **Routing stays in SEDSnet.**
- **Mixed RFD900x and LR2021 fleets: documented only** (answer 12). RFD900x
  radios are used until the LR2021 design is done.

---

## 6. Application changes: station command repeats stop at the ack (answer 5)

`docs/station-command-repeats.md` rows 6–8 lose their safety exceptions.

| Row | Today | New |
|---|---|---|
| 6: ABORT copy in every station window (sticky until the AV bay shows Aborted, or 4.8 s) | driver `AbortGapCopies` | **removed.** The ABORT goes by SEDSnet reliable delivery (station retransmit 500 ms, answer 6; or the per-window ABORT cadence of option A6). It stops at each owner's ack (`Delivered` / `AllOwnersAcked`). On Exhausted, the GS re-originates, keeping the header stamp, if any owner is still un-acked and Pilot is not due |
| 7: FLIGHT_STATE=15 +110/+220 ms copies | driver `AbortStateBurst` | **removed.** FLIGHT_STATE=15 goes as the ABORT's companion with its own reliable delivery, and stops at the ack |
| 8: RRLS repeat | RRLS decodes the ABORT, then repeats every turn until it hears no copy for 1 s | the RRLS repeats each flagged copy once (a relay, 4.3). The station sets the flag only until the ack |
| 4: raw injection when unrouted | radio injector | `force_side`; same triggers, stop at the ack |
| Pilot rule | `drop_abort_repeats` | the application cancels re-origination and clears relay-repeat once Pilot is due |

**The stop decision is the GS application's** (rule 5; review M-C).

- **The owner set** is the boards that register the ABORT endpoint and
  handle it (VB, AB, FC). PB only declares the class
  (`PowerBoard26 telemetry.c:224`) and has no ABORT handler. Counting PB
  would mean re-origination never ended before Pilot.
- **Inputs: both are required, per owner board.**
  - the SEDSnet ack (`Delivered`) for that board, **and**
  - that board's status showing the Abort latched.
- This is the hardest combination to forge, and it is recommended.
- **Why both.** An ack only means "delivered to the handler", not "latched".
  VB returns OK for a stale-timestamp ABORT. Today's sticky copies ran until
  the board showed Aborted.
- While one input is missing, re-origination on Exhausted continues, until
  Pilot is due or the automatic-ABORT rule below applies.
- The PQ plan authenticates both inputs. Until then they are forgeable, and
  Rylan has accepted that.

**Automatic ABORT after Launch acceptance** (review H-B).

- An **automatic** ABORT is never re-originated after Launch acceptance.
- Its pending reliable send is **cancelled at the auto-aborts-off point**
  ("auto aborts off only after acceptance + ack").
- **Why.** Otherwise one automatic ABORT queued pre-launch to an away or
  un-acking board would be re-originated every few seconds across Launch
  acceptance. That breaks "no automatic abort after launch", which is a rule
  about sending (the boards would refuse it anyway).
- A **manual** ABORT is unaffected: it always goes through.

**Other application changes:**

- **HEARTBEAT.** The radio skip is removed (answer 7); every 500 ms heartbeat
  goes.
- **GPS thinning** moves to RF's application.
- **The Abort readback queries** use the per-send Control class.

---

## 7. Driver changes

**GS and RRLS.**

- **Delete** the ABORT recognisers, the copies, bursts and absorption, the
  backlog's type lanes, the receipt and command contracts, the heartbeat
  skip, classification by source address, and the beacon flight state.
- **The writer becomes** the pull loop + window placement + yields + framing
  v2.

**RF.**

- **The queue becomes a pull client** with 2-write staging.
- **Removed:** priority and flow tables, stale drop, replacement, eviction,
  the control reserve, retry suppression, the 7:1 dequeue, ACK contracts,
  GPS thinning and the RX type de-dup.
- **Turn logic** gains E, YIELD and the tail.
- **FEC and the time-sync watch** key on the hints.

---

## 8. Air accounting

The capacity figures are in 5.3. The link estimate SEDSnet declares
(`slot_grid::window_link_estimate`) is recomputed for P = 250 ms.

---

## 9. Launch-path changes (each needs Rylan's yes)

| # | Change | Before | After | Status |
|---|---|---|---|---|
| L1 | Wait for a station window | ≤ 200 ms | ≤ 330 ms with free yields; first copy ≤ 369 ms | needs Rylan's yes |
| L2 | Who orders Launch frames on the radio | GS driver content rules | SEDSnet order from declared or discovered classes (FLIGHT_STATE/FLIGHT_COMMAND −1, ABORT −2) | needs Rylan's yes |
| L3 | Placement in the station window | after an owed Abort, then in order | by class: Safety first, Launch next in the same write | needs Rylan's yes |
| L4 | RF RX de-dup of Launch frames | type/CRC filter, silent drop | anti-replay; a duplicate is re-receipted at most once per R ≤ 250 ms (RF's responses change) | needs Rylan's yes |
| L5 | RF TX of the FC's Launch receipts | ACK contracts, 7:1 streak; about 170 ms when the write window is missed | SEDSnet order; ≤ 280 ms after RF's early E (+110 ms) | needs Rylan's yes |
| L6 | Retry suppression | RF byte compare | SEDSnet: no retransmit while the original is unpulled | needs Rylan's yes |
| L7 | Bytes on the wire | `A5 5A len` + RR marker | 5 B v2 header with CRC-8 (same size) | needs Rylan's yes |
| L8 | Time-sync stamp for the clock-step fix | RF watches priority 254 | RF watches `timing_sensitive` | needs Rylan's yes |
| L9 | RF step inhibit by flight state | application | unchanged | needs Rylan's yes (no change) |
| L10 | Beacon | carries RF's FLIGHT_STATE | does not | needs Rylan's yes |
| L11 | Batch exemption on **every board** | by name and priority (`shared.rs:73-76`, `batch_tx.rs:119`) | max wait 0 by declaration or discovery; unknown types never held longer than the default max wait (0 on boards) | needs Rylan's yes |
| L12 | FLIGHT_STATE class | data | −1 on **all boards** | needs Rylan's yes |
| L13 | Urgent band vs `MAX_PRIORITY_BURST` | burst can serve an old low-priority item first | urgent band exempt on **all boards** | needs Rylan's yes |
| L14 | Station `reliable_retransmit_ms` | 400 ms × 12 | 500 ms × 10: span 5 s nominal, up to about 8.3 s at the worst attempt spacing of 830 ms | needs Rylan's yes |
| L16 | Runtime property merging (H-A) | n/a | learned properties never change classes, the Safety link class or safety bits; only max waits merge | needs Rylan's yes |
| L17 | Launch frames through a hop that has not learned the schema (M-B) | n/a | cannot happen on the relays and consumers that compile the essentials in; elsewhere forwarded as unknown at priority 0 with no reliable handling at that hop | needs Rylan's yes |
| L18 | FEC on Launch frames (M3) | not covered (command exclusion) | covered as ordinary symbols; a repair may be carried to the next window in its own modem packet; a lone write's partial-block repair is a delayed copy about 400 ms later | needs Rylan's yes |
| L15 | Launch round trip vs retransmit | about 400 ms retransmit | the worst round trip (369 + FC + 280 ms) can exceed 500 ms; more absorbed and re-receipted FLIGHT_COMMAND retransmits | needs Rylan's yes |

**Unchanged:**

- what Launch sends, and when the application sends it;
- the Launch admission and lock;
- the VB's AB-acceptance rule;
- "auto aborts off only after acceptance + ack";
- the 850 psi rule;
- the no-repeat rule for the Launch FLIGHT_STATE.

---

## 10. ABORT-timing changes (each needs Rylan's yes, except A20)

| # | Change | Before | After | Status |
|---|---|---|---|---|
| A1 | Wait for the first copy | ≤ 200 ms | ≤ 330 ms (free yields); mean first copy about 185 ms (idle ground) | needs Rylan's yes |
| A2 | Station safety budget and window | 120 B, 106 → 173 ms | 248 B, 106 → 200 ms, latest open 125 (139 by actual size) | needs Rylan's yes |
| A3 | RRLS slot | 88 B, 164 → 205 ms | 200 B, 191 → 255 ms | needs Rylan's yes |
| A4 | Overruns | possible (5.1) | impossible; refused and logged | needs Rylan's yes |
| A5 | Same-turn RRLS repeat | fails for a real pair | works when the station's copy ends before the RRLS starts | needs Rylan's yes |
| A6 | Copy cadence | a copy every window, sticky until the AV bay shows Aborted | **stop at the ack**: SEDSnet retransmit at 500 ms (answer 6). **Option:** ABORT declares `retransmit_each_window`, so retransmits fall due at each link window (≈ 250 ms), with R ≤ 125 ms on the radio side and **20 retries** (keeping the 5 s span). The option partly reverses answer 6 for ABORT, so it is **Rylan's explicit choice**. Section 11.2 shows what FEC changes | needs Rylan's yes (and a choice) |
| A7 | FLIGHT_STATE=15 +110/+220 copies | yes | removed; companion with reliable delivery | needs Rylan's yes |
| A8 | Heard-gap jitter | ABORT re-sends only | every retransmission (hint) | needs Rylan's yes |
| A9 | Beacon Aborted flag and flight state | sent | removed | needs Rylan's yes |
| A10 | RF de-dup | type filter | anti-replay, rate-limited re-receipt | needs Rylan's yes |
| A11 | RRLS repeat trigger | decodes the ABORT | relay-repeat bit, once per heard copy | needs Rylan's yes |
| A12 | RRLS repeat stop | no copy for 1 s, AV bay shown, or Pilot | the station clears the flag at the ack; Pilot | needs Rylan's yes |
| A13 | Unrouted injection | raw injector | `force_side` | needs Rylan's yes |
| A14 | Abort readback queries | type check | per-send Control class | needs Rylan's yes |
| A15 | Pair write | type check | companion | needs Rylan's yes |
| A16 | First write never out of turn | yes | yes | needs Rylan's yes (no change) |
| A17 | ABORT protections on every board | by name | declared by the owner, discovered by others; checked by the owner | needs Rylan's yes |
| A18 | ABORT class | −1 on all boards except GS/RRLS | −2 on **all boards** | needs Rylan's yes |
| A19 | Urgent band and the burst cap | as L13 | as L13 | needs Rylan's yes |
| A20 | VB/AB re-delivered manual ABORT | every delivery bumps the recovery epoch (`ValveBoard26 thread_comm.c:842-853, 175-183`; `ActuatorBoard26 thread_comm.c:702-715`). The untimed and text paths call `thread_comm_request_manual_abort()` with source 0 (`ValveBoard26 thread_comm.c:1616`) | a delivery with the same header stamp is acknowledged only; a new stamp behaves as today. **The untimed paths also pass the header stamp** (being implemented on VB and AB now) | **approved** |
| A21 | Re-origination | none | on Exhausted only, keeping the header stamp; stops at the ack or when Pilot is due | needs Rylan's yes |
| A22 | ABORT stop decision | GS driver, on board status | GS application; both inputs required per owner: the ack **and** the board's latched status (authenticated once PQ lands; forgeable until then, accepted) | needs Rylan's yes |
| A23 | ABORT through a hop that has not learned the schema yet | n/a | cannot happen on relays and consumers (essentials compiled in, M-B); other hops forward it as unknown | needs Rylan's yes |
| A24 | Automatic ABORT after Launch acceptance (H-B) | n/a | never re-originated after Launch acceptance; pending send cancelled at the auto-aborts-off point | needs Rylan's yes |
| A25 | FC handling of a re-delivered untimed ABORT (M-A) | the FC's untimed path calls `fc_recovery_manual_stop(0)` (`fc_recovery_owner.c:520`), and its same-source check excludes 0 (`:134`), so `advance_epoch()` runs on every delivery | the header stamp is passed on the untimed path; the same stamp is acknowledged only (as A20) | **needs Rylan's yes (new ABORT-path item)** |
| A26 | Runtime property merging (H-A) | n/a | as L16 | needs Rylan's yes |
| A27 | FEC on ABORT and its FLIGHT_STATE (M3) | not covered (ABORT-critical exclusion) | covered (content-agnostic). A repair may be carried to the next window in its own modem packet. A lone pair write's partial-block repair is a byte-identical delayed copy (about 263 B, about 400 ms later), made by the link | needs Rylan's yes (explicit, under no-needless-repeats) |

---

## 11. Timing under loss, with and without FEC (msg558)

### 11.1 What FEC exists today (read-only check)

| Item | Finding |
|---|---|
| Scheme | SEDSnet packet FEC `FecParams::RADIO`: k = 2, r = 1 (one XOR repair per two frames), a partial block flushed after 400 ms. **Adaptive**: no repairs below 2 % measured loss (with probes), back on at 3 % (SEDSnet `src/fec.rs:178-186`; GS `comms/radio_fec.rs:1-31`; RFBoard26 `docs/rfd900-air-budget.md` "Packet FEC in the turn") |
| **Station uplink** (GS → RF) | Protects ordinary writes on the locked grid only. **Not** ABORT-critical writes, **not** receipt or command-contract writes (Launch FLIGHT_COMMAND and FLIGHT_STATE are commands), **not** time sync. Repairs are held to the end of the station window and written only if they still end by its deadline; the rest are dropped, never carried into a later turn (`radio_fec.rs:10-31`) |
| **RF downlink** (RF → GS) | Ordinary batches only. Not ACK batches, commands or control items, and not items with time sync. The repair goes in the same DMA item if it fits; otherwise it is dropped (`radio.c:1489-1497`, `radio_fec.h`) |
| **RRLS** | Off the grid, relaying or heard-gap: nothing is protected and no repair is sent. Received repairs are always decoded |
| **RFD900x modem** | The ASYNC firmware has **no ECC setting** (`docs/backend/radio-link-stats.md`: "ASYNC has no ECC register"). The shipped profile (`GroundStation26 backend/comms/rfd-profile.json`) sets `broadcast_retries: 0`, so there are no modem retries either. The optional `config/radio/rfd-async-64k-low-latency.json` has `broadcast_retries: 1`. The no-retries statement applies to the shipped profile |
| Airtime cost | One repair per two protected frames, about the larger frame's size + about 16 B: up to +50 % of the protected bytes while loss is ≥ 3 % |

**So today FEC never covers ABORT, its FLIGHT_STATE, Launch frames or
receipts, in either direction.** The RAW columns below are what today's
design would give for those frames. FEC helps only telemetry.

**In the new design** FEC stays link-level and content-agnostic:

- The type-based exclusions (G21 on the GS, R11 on RF) are removed.
- The **only** exclusion is the `timing_sensitive` hint (time sync).
- Every other pulled frame is protected, Safety and Control included. There
  is no ABORT-specific inclusion or exclusion.
- Repairs never go ahead of data, and never into a write that would then
  miss its deadline.
- **To help ABORT and Launch, a repair must be allowed to be carried to the
  node's next window.** A block's partner and repair usually cannot fit in
  the same station window after a 247 B pair. This is new, and part of open
  question 4.
- The CRC-8 header and the unwrapped station writes do not affect FEC:
  repairs are ordinary SEDSnet frames (`0x68`/`0x69`) in B5 frames.

### 11.2 Model

- Independent loss *p* per modem packet. The pair is lost together.
- **Attempt spacing.** The worst attempt spacing is the retransmit interval
  plus a 330 ms wait (free yields): 830 ms with a 500 ms retransmit. With
  `retransmit_each_window` it is 330 ms.
- **FEC model assumptions** (review M1). Each is a design requirement in the
  new design, or the table does not hold.
  1. **One FEC symbol per air write**, not per SEDSnet frame. The driver
     protects each UART write as one symbol, so the block partner is always
     a different air packet.
     - If each pulled frame were its own symbol, the ABORT and its
       FLIGHT_STATE companion would be each other's partner, and would be
       lost together.
  2. **A carried repair goes in its own modem packet** (a separate UART
     write), never in the same packet as a retransmit. Otherwise the
     per-window column does not hold.
  3. **Adaptive FEC is already on.** It is off below 2 % measured loss, so at
     the start of a fade repairs may be missing.
  4. **The repair arrives one window (250 ms) after the frame.**
  - A lost frame is recovered when its partner and its repair both arrive.
  - **The per-attempt residual loss is p·(1 − (1 − p)²).**
- **A partial block is a delayed copy.** With no partner write, the block
  flushes after 400 ms. The repair of a one-symbol block is then a
  byte-identical copy of the ABORT pair write: about 263 B, two modem
  packets. In effect it is a delayed second copy made by the link.
  - This needs **Rylan's explicit yes under no-needless-repeats** (L18,
    A27).
- **A repair carried after its frames were acked** wastes up to about 263 B
  of the next window. SEDSnet drops a carried repair whose protected packets
  have all been reported acked. This is generic: it is decided by delivery
  state, not content.
- The 99 % figure is the first time at which the probability of no delivery
  is ≤ 1 %, counting direct copies and repairs.

| raw loss *p* | 5 % | 10 % | 20 % | 30 % | 40 % | 50 % |
|---|---|---|---|---|---|---|
| residual after FEC | 0.5 % | 1.9 % | 7.2 % | 15.3 % | 25.6 % | 37.5 % |

### 11.3 ABORT and Launch at 99 %, worst case (ms; real pair, direct path)

| raw *p* | ABORT, 500 ms, RAW | ABORT, 500 ms, FEC | ABORT, per-window (A6), RAW | ABORT, per-window, FEC | Launch, 500 ms, RAW | Launch, 500 ms, FEC | today ABORT / Launch |
|---|---|---|---|---|---|---|---|
| 5 % | 1220 | 640 | 720 | 640 | 1199 | 619 | 460 / 638 |
| 10 % | 1220 | 1220 | 720 | 720 | 1199 | 1199 | 460 / 638 |
| 20 % | 2050 | 1470 | 1050 | 970 | 2029 | 1449 | 660 / 1038 |
| 30 % | 2880 | 2050 | 1380 | 1050 | 2859 | 2029 | 860 / 1438 |
| 40 % | 4540 | 2880 | 2040 | 1380 | 4519 | 2859 | 1260 / 2238 |
| 50 % | 5370 | 3710 | 2370 | 1710 | 5349 | 3689 | 1460 / 2638 |

- **With RRLS (RAW):** ABORT at 500 ms is 559, 1389, 1389, 2219, 3049 and
  3879 ms for 0–50 % loss; per-window it is 559, 889, 889, 1219, 1549 and
  1879 ms. Repairs are not relay-repeated.
- **Reliable span.** The ABORT and Launch columns at 500 ms need ≤ 7
  attempts, which is within the 10 retries (5 s nominal span, up to 8.3 s at
  the worst 830 ms spacing). So **neither exhausts**, even at 50 % RAW, and
  revision 4's "past the 5 s span" was wrong.
- **First copy, any loss:** 391 ms. **HEARTBEAT:** a 3 s timeout needs 5
  consecutive losses.

### 11.4 Burst loss

FEC with k = 2 over about 250–400 ms blocks does **not** help against fades
longer than a window. The frame, its partner and its repair are all lost
together.

| Fade | 500 ms retransmit | per-window (A6) |
|---|---|---|
| 1.5 s (flight profile) | 1.5 s + 0.83 + 0.06 ≈ 2.4 s | 1.5 s + 0.33 + 0.06 ≈ 1.9 s |
| 3 s (harsh profile) | ≈ 3.9 s | ≈ 3.4 s |

The worst case is the fade, plus the next attempt, plus the air time.

### 11.5 What it means for A6

- **With content-agnostic FEC (11.1) at realistic losses (5–20 %), the
  500 ms cadence reaches 0.6–1.5 s.** That is close to per-window RAW
  (0.7–1.1 s).
- **At 30–50 % loss, or in fades, per-window still roughly halves the
  time.**
- **Without the FEC change, FEC changes nothing for ABORT and Launch.** The
  RAW columns apply.
- **Launch stays inside its retry span at 99 % for independent loss.** 7
  attempts are needed and 11 are available (the first send plus 10 retries).
  - 11 straight losses at 50 % is about 0.05 %.
  - A 3 s fade takes about 4 attempts.
  - **If it does exhaust, the Launch fails.** The Launch FLIGHT_STATE is not
    resent, by rule, so the operator re-issues Launch.
- Recommendation: adopt FEC coverage for all non-timing-sensitive frames
  (open question 4). Keep A6 as Rylan's explicit choice for heavy loss and
  fades. Measure both in the Stage 5 simulations (fades included).

---

## 12. Implementation plan

The stages run in order. Each lists its repositories, fail-first tests and
gates.

### Stage 0: approvals

Rylan says yes or no to each of L1–L18 and A1–A19 and A21–A27 (A20 is
approved), chooses the A6 cadence, and decides on FEC coverage (11.1). No code before that.

### Stage 1: SEDSnet 12.0 additions

**Repository:** SEDSnet, on the batch-levels branch (`wt-sedsnet-latency`).
Released as 12.0 by tag; check crates.io and PyPI.

**Contents:**

- declared properties (3.1);
- snapshot v4 type-entry extension and merge rules;
- unknown-type defaults (3.2);
- `require_properties`;
- urgent-band class order and the burst exemption (3.3);
- link hints, send options, delivery events, re-origination on Exhausted,
  re-receipt rate limit, one copy per window, the optional
  `retransmit_each_window` (3.4);
- the pull API in Rust, C and Python (3.5).

**Fail-first tests (written first, failing on 11.0):**

1. An ABORT-named type with no declaration gets no special handling (the
   library holds no names).
2. A node with no configuration file learns ABORT's properties from a peer's
   snapshot and applies them to the next packet.
3. An unknown type is forwarded and never held longer than the default max
   wait.
4. Merge: only the max wait merges (smaller wins). A learned urgent class,
   Safety link class or safety bit is ignored unless the type is on the local
   allow-list or the entry is owner-authenticated. Learned values expire when
   the owner's entry is withdrawn or not refreshed.
5. `require_properties` fails on a missing property at the owner.
6. In the urgent band, −2 goes before −1, and an urgent frame is never held
   by the burst cap.
7. A pull below the head frame's size returns a smaller frame and pins the
   head.
8. A companion follows its leader.
9. Exhausted → re-originate keeps the header stamp and takes a new sequence.
10. A duplicate is re-receipted at most once per R.
11. A retransmit within the same window is absorbed as a write.
12. C and Python parity.

**Gates:**

- **FC speed:** per-packet dispatch and receive time on the FC benchmark
  within ±2 % of 11.0.
- **FC size:** flash +1 KB or less, with no link feature compiled (checked
  from the map file).
- **Board RAM:** `link-pull` + `delivery-events` ≤ 1 KB extra.
- **Snapshot v4:** the extension adds ≤ 4 B per type.
- **Fuzzing:** the snapshot decoder and the pull API.

### Stage 2: board firmware

**Repositories:** ValveBoard26, ActuatorBoard26, FlightComputer26,
PowerBoard26, gateway-board26, RFBoard26 (declarations only here).

**Contents:**

- move to SEDSnet 12.0 (main, after release);
- consumers keep minimal declarations; owner properties come by discovery;
- classes per 3.3 on all boards;
- **A20 on VB and AB**, including the untimed paths (header stamp);
- **A25 on the FC**, if approved.

**Fail-first tests:**

- **A20:** a second delivery of the same manual ABORT (same header stamp)
  leaves `g_thread_comm_recovery_epoch`, the safety report and the tickets
  unchanged. This fails today. A new stamp still bumps the epoch.
- **A25:** a second delivery of the same untimed ABORT leaves the FC's epoch
  unchanged. This fails today.
- A board with its compiled essentials and no configuration file receives,
  receipts and acts on ABORT before discovery.

**Gates:**

- every board's full suite and sims;
- no behaviour change other than the listed L/A items (the launch gate,
  Stage 5);
- Mac review of all board firmware.

### Stage 3: GS + RRLS

**Repository:** GroundStation26, one branch.

**Fail-first tests against today's code:**

- `abort_pair_fits…` with a 96 B reason fails against 120/88;
- a real pair at 126 ms ends past 173 ms;
- an RRLS repeat of 156 B from 164 ms ends past 210 ms;
- a grep test: no file under `comms/`, `radio_io/` or `rrls/` uses
  `data_type(` or `peek_frame_info`;
- repeats stop only when both the ack and the latched status are in, per
  owner (rows 6–8);
- an automatic ABORT is not re-originated after Launch acceptance, and is
  cancelled at the auto-aborts-off point;
- a forged snapshot declaring a type at −2, `critical` or
  `relay_repeat_allowed` changes nothing (it fails today's merge, which has
  no such rule);
- no ABORT stop from beacon content.

**Contents:**

- pull loop, framing v2 with CRC-8, plan 250, free yields with the RF tail;
- removal of the content rules;
- application repeats stop at the ack, with re-origination on Exhausted;
- `reliable_retransmit_ms` 500;
- heartbeat skip removed; beacon v2;
- the owner checks (`require_batch_max_wait_zero`, `require_properties`) in
  the GS application.

**Tests to run:**

- all abort sims (`raw_uart_tests/abort_*`, retirement, owner-ack loss,
  refusal storm);
- RRLS takeover and abort;
- `abort_after_pilot`, `manual_abort_resend`;
- fullnet abort set;
- Python `python3 -m unittest discover -s tests`.

**Gate:** the simulation evidence in Stage 5 shows no collision and no size
refusal.

### Stage 4: RF board radio driver

**Repository:** RFBoard26.

**Contents:**

- pull client with 2-write staging;
- framing v2 and beacon v2;
- E, YIELD and the tail;
- period 250 with an absolute 60 ms burst;
- removal of R2–R12;
- GPS rate in the application.

**Fail-first tests:**

- an unknown type passes unclassified;
- `radio.c` references no SEDSnet type id.

**Suites:** `test_radio_turn_grid`, `test_radio_turn_cadence`, the FEC and
partial-frame tests, `test_abort_relay_receipt`, `test_radio_tx_timing_health`.
The GPS thinning, control FIFO, receipt and obsolete-drop tests become
application or SEDSnet-order tests.

**Gate:** net RAM, staging plus the SEDSnet radio-side queue, is no larger
than today's (staging alone goes from 2056 B to about 520 B).

### Stage 5: integration and launch gate

**Simulations** (GS fast simulator and fullnet), on dev before and on the
branch after.

- **Profiles:** bench 1 %; flight (5 % + 1.5 s fades); harsh (20 % + 3 s
  fades); iid 10 / 30 / 50 %; each with and without the RRLS.
- **Measures:**
  - bytes/s per direction;
  - p50/p99 latency per class;
  - idle air;
  - tail bytes and early starts;
  - ABORT first copy and delivery;
  - copies per Abort (must stop at the ack);
  - HEARTBEAT gaps;
  - collisions (must be 0);
  - size refusals (must be 0);
  - long blackouts (60–120 s) with normal station traffic.

**Launch gate** (`launch_gate.rs`, `launch_core.rs`, held launch, admission
latency, flight command order). Expected differences, each tied to an
approved row:

- latency bounds L1, L5, L14, L15;
- order by class (L2, L12);
- duplicate re-receipts (L4);
- urgent burst exemption on all boards (L13);
- repeat counts (A6, A7, A11, A12).

**Anything else blocks landing.**

**Order of landing:**

1. SEDSnet 12.0 release;
2. board, GS and RF branches pinned to it;
3. full suites;
4. Mac review;
5. GS and RFBoard26 dev pushed together;
6. board `main` fast-forwarded after dev passes.

**Nothing is flashed by this work.**

**Docs in the same commits:**

- `docs/backend/radio-slot-grid.md`;
- `docs/station-command-repeats.md` (rows 4 and 6–8);
- `docs/abort-confirmation.md`;
- RFBoard26 `docs/rfd900-air-budget.md`;
- the SEDSnet design notes and C header docs;
- `docs/backend-contract.md` if `/api/radio/link_stats` changes.

### Risks

- **ABORT and Launch latency under heavy loss** roughly doubles with "stop at
  the ack" + 500 ms (section 11). The mitigation is the A6 per-window option.
- **RF downlink −20 % under full ground load.** Measure first.
- **Discovery.** Until a relaying hop learns ABORT, it forwards it at data
  class (A23). Measure the time-to-learn in fullnet.
- **Authenticity.** The ABORT stop and the acks are forgeable until the PQ
  critical-type MAC lands (rule 5); Rylan has accepted this.
- **12.0 breadth.** The batch levels plus these additions are a large
  release. Feature gates keep the FC unchanged.

---

## 13. Still open

1. **A6:** the ABORT retransmit cadence. The station-wide 500 ms, or
   per-window for ABORT (Rylan's explicit choice; partly reverses answer 6; see 11.5)?
2. **Rows L1–L18 and A1–A19, A21–A27:** individual yes or no. A25 is a new
   ABORT-path firmware item on the FC.
3. **The RRLS's application kinds as SEDSnet types:** a follow-up (answer
   11).
4. **FEC on Safety and Control frames** (11.1): approve covering them
   (content-agnostic; only `timing_sensitive` is excluded) and carrying a
   repair into the node's next window?

---

## 14. Questions for Rylan (plain language)

One line each, with my recommendation.

**Choices:**

1. **ABORT retry speed (A6).** Should SEDSnet retry an ABORT at every radio
   window (about 250 ms) instead of every 500 ms? It still stops at the ack.
   **Recommend yes.** It roughly halves the worst ABORT time in heavy loss
   and fades (2.4 s vs 5.4 s at 50 % raw), and FEC does not help in fades.
2. **FEC on ABORT and Launch (L18, A27).** Should the parity layer protect
   every frame except time sync, ABORT and Launch included? **Recommend
   yes.** At 5–20 % loss it brings the 500 ms ABORT/Launch times down to
   about 0.6–1.5 s.
3. **Carried repairs.** May a parity packet that misses its window go in the
   node's next window, as its own radio packet? **Recommend yes.** Without
   it, the parity for an ABORT write almost never fits.
4. **Partial-block copy.** When a write has no partner, the parity packet is
   an exact delayed copy, about 400 ms later. Accept this link-made copy
   under no-needless-repeats? **Recommend yes.** It is one copy per lone
   write, it stops by itself, and it is dropped once acked.
5. **FC untimed ABORT (A25).** Change the FC so a re-delivered untimed ABORT
   with the same stamp does not bump its recovery epoch, as A20 does on
   VB/AB? **Recommend yes.** Re-origination needs it.

**Rows needing a yes or no, grouped** (A20 is already approved):

- **Turn timing and waits:** L1, L5, L15, A1, A2, A3, A4, A5, A16 (free
  yields: worst first ABORT copy 391 ms, Launch 369 ms, RF receipt
  280 ms). **Recommend yes.**
- **Retry interval:** L14 (500 ms × 10). **Recommend yes.**
- **Ordering and classes:** L2, L3, L12, L13, A18, A19 (ABORT −2, commands
  and FLIGHT_STATE −1, urgent band exempt from the burst cap, all boards).
  **Recommend yes.**
- **Safety of schema learning:** L16, A26 (classes and safety bits never
  learned from the network), and L11, L17, A17, A23 (relays and consumers
  compile in the essentials; others forward unknown types). **Recommend
  yes.**
- **Repeats and the stop rule:** A6, A7, A11, A12, A21, A22, A24 (stop at
  ack **and** latched status; re-origination only after SEDSnet gives up;
  never an automatic ABORT after Launch acceptance). **Recommend yes.**
- **Duplicates and receipts:** L4, L6, A10. **Recommend yes.**
- **Wire, beacon and small items:** L7, L8, L9, L10, A8, A9, A13, A14, A15.
  **Recommend yes.**
- **FEC:** L18, A27 (questions 2–4 above).
- **FC firmware:** A25 (question 5).

---

**Note on Appendices A and B.** Their "Replacement" columns date from
revision 3. Where they say `Repeat::EachWindow`, `Repeat::AtOffsets`, the
AV-bay-shown stop or the 4.8 s copy window, section 6 supersedes them:
repeats now stop at the ack, with re-origination on Exhausted.

## Appendix A. GS items (re-derived at origin/dev f07c1e0e)

ABORT path (G1–G21), pacing and classification (G22–G28). Files are under
`backend/src/`.

| # | What it does today | Where | SEDSnet field read | Replacement |
|---|---|---|---|---|
| G1 | identifies ABORT through a side-transport peeker | `comms/raw_uart_frame.rs:242-262` `is_sdk_abort_frame`, `sdk_frame_type` | type | gone; class from hints |
| G2 | identifies the Abort's FLIGHT_STATE=15 by unpacking the payload | `comms/air_turn.rs:188-192` | type + payload | companion option (3.4) |
| G3 | first write of an Abort-critical packet never held by pacing | `air_turn.rs:643-698` (`abort_critical_id`, `new_abort_write`) | type, payload, packet id | Safety class pulled first; placement only by the window |
| G4 | safety-slot admission on the locked grid; first write waits for the heard gap when unlocked | `air_turn.rs:760-858` (`sync_turn_for`, `first_abort_waits_for_gap`); `comms/rfd_capacity.rs:216-270` | via G1/G2 | 4.2 placement rules by class; heard-gap mode unchanged by node id |
| G5 | jittered ABORT re-sends 0–20 / 0–40 ms | `air_turn.rs:556-622` `AbortCopies` | via G1 | `retransmission` hint jitter in heard-gap mode (A8) |
| G6 | ABORT copy every window / heard gap, 4.8 s or sticky | `air_turn.rs:360-470` `AbortGapCopies`; `comms/uart_device.rs:80-160` | via G1, packet id | application `Repeat::EachWindow` (section 6) |
| G7 | sticky owed flag set by the operator re-send | `air_turn.rs:474-500`; `manual_abort_resend.rs:546,593,615,759,783,799` | none (state) | repeat handle cancel at the same sites |
| G8 | +110/+220 ms FLIGHT_STATE=15 copies | `air_turn.rs:195-245` `AbortStateBurst` | type + payload | `Repeat::AtOffsets` |
| G9 | owed FLIGHT_STATE rides each copy | `air_turn.rs:246-290` | packet id | companion + repeat |
| G10 | copies stop when RF, FC and PB show the Abort | `air_turn.rs:296-306` `AV_BAY_ABORT_SHOWN` | none (board status, app) | application cancels |
| G11 | Pilot open drops every copy | `air_turn.rs:504-530`; `abort_after_pilot.rs:356` | none | application cancels every handle + RRLS cancel |
| G12 | copies retired when SEDSnet no longer pending | `air_turn.rs:540-552` (`export_reliable_pending_stats`) | none | delivery events (3.4) |
| G13 | one ABORT per window; SDK re-send absorbed | `air_turn.rs:668-690`; `comms/slot_grid.rs:552-560` | via G1 | SEDSnet one-copy-per-window for every packet |
| G14 | ABORT + FLIGHT_STATE=15 as one write; backlog pops ABORT then its FLIGHT_STATE first | `comms/uart_send.rs:221-245`, `uart_device.rs:40-50`; `telemetry_task/radio_io/backlog.rs:384-440,477` | type + payload | companion pulled with its leader |
| G15 | standby RRLS decodes the heard station ABORT and repeats it per turn | `air_turn.rs:700-745, 860-928`; `rrls/mesh_ingress.rs:186-215` | RR kind, type, packet id | relay-repeat bit (4.3) |
| G16 | RRLS 10 s ABORT-only egress | `rrls.rs:165-178`; `mesh_ingress.rs:172-200` | type | egress allowlist by link class |
| G17 | Abort readback queries take critical air | `air_turn.rs:310-333` | type | per-send Control class |
| G18 | mesh/command-pair writes bypass the turn when they carry ABORT | `air_turn.rs:150-163`; `raw_uart_frame.rs:238` | RR kind, type | gone (placement by class) |
| G19 | radio lanes by type: transport priority 255 for ABORT, protected types, operator-control lane, urgent first, own-retransmit, must-not-starve, station-answered requests | `telemetry_task/radio_io.rs:66-223` | type, reliable flags, payload | SEDSnet order from declarations; ingress target filter |
| G20 | raw radio injection of an unrouted Abort | `manual_abort_resend.rs:80-100` | none (bypasses routing) | `force_side` |
| G21 | FEC excludes Abort-critical, receipts, commands, time sync | `uart_send.rs:470-490`; `comms/radio_fec.rs:137` | type | hints: Safety and Control never FEC-trailed; `timing_sensitive` |
| G22 | HEARTBEAT liveness priority 251 and the 1 s radio skip | `comms.rs:153`; `radio_io.rs:43-65`; `radio_io/transport.rs:39-75` | type | declaration (IMMEDIATE + latest_value); skip removed |
| G23 | time-sync priority 250 | `comms.rs:155`; `radio_io/backlog.rs:512` | type | SEDSnet class 0 + `timing_sensitive` |
| G24 | receipt/command contracts and batching | `comms.rs:175-340`; `uart_send.rs:255-280` | type, ACK payload, reliable header | removed; SEDSnet orders receipts |
| G25 | heard air classified by SEDSnet source address | `air_turn.rs:31-55` | source address, RR kind | node id in sync1 |
| G26 | beacon flight state parsed | `slot_grid.rs:352-375` | (RF's FLIGHT_STATE) | beacon v2 without it |
| G27 | RRLS relay queue classes by decoded type (GPS 255, ABORT 254, reliable ≥ 16) | `rrls/mesh_ingress.rs:6-45`; `rrls/mesh_queue.rs:38-60` | type, reliable header | header link class |
| G28 | oversize write may run past the deadline | `comms/rfd_capacity/turns_and_admission.rs` (`fits`); `docs/backend/radio-slot-grid.md` | none | removed; refused and logged (4.2) |

Not radio (unchanged): `radio_io/away_drops.rs` (umbilical away-drops), the
umbilical `is_recovery_control_frame` use for recovery draining.

## Appendix B. RF items (re-derived at RFBoard26 origin/dev 61af977)

| # | What it does today | Where (`Core/…`) | SEDSnet field read | Replacement |
|---|---|---|---|---|
| R1 | UART framing `A5 5A`/`A6 5B`/`A7 7A` + len u16 (1..1024); RX requires the inner SEDSnet/RR CRC32; RR unwrap admits kinds 5, 6 only | `Src/radio.c:25-33, 2609-2747`; `Inc/recovery_mesh.h:19-46` | trailing CRC32 position, RR marker | framing v2 (4.1); the CRC check stays (it is on the payload's own CRC, not its type) |
| R2 | priority table (discovery 255; time sync, managed vars, FLIGHT_STATE, AV_BAY_UNDERGLOW, literal 134 → 254; others schema priority ≤ 253), class table, flow id = FNV(type, source) | `radio.c:517-647` | type, source | SEDSnet order |
| R3 | stale drop of priority < 254 after 1500 ms | `radio.c:83-85, 851-865` | (priority from R2) | SEDSnet (batch levels and the type's lifetime) |
| R4 | same-flow replacement for non-application classes and HEARTBEAT | `radio.c:686-689, 953-964` | type, source | `latest_value` declarations |
| R5 | capacity eviction of the lowest priority | `radio.c:966-1001` | (R2) | none: 2-write staging; SEDSnet keeps the rest |
| R6 | control reserve 256 B / 2 slots; "independent control"; lookahead caps | `radio.c:70-76, 1081-1124, 1148-1161, 1175-1185` | type, flags | none (pull) |
| R7 | retry suppression by byte compare | `radio.c:1051-1078` | flags, CRC | SEDSnet: no retransmit queued while the original is unpulled |
| R8 | 7:1 control/FIFO dequeue; batching by priority/class/flow; idle-close and in-burst start for critical frames; compact bundle packing | `radio.c:466-482, 1186-1257, 1377-1513` | type, source | SEDSnet order; link packing of whatever is pulled (4.2) |
| R9 | ACK contracts (decodes the ACK payload's logical id), borrowed ACK, closed-ACK memory; obsolete drop | `radio.c:1737-1826, 2322-2352, 2861-2891` | type 1, ACK payload | SEDSnet receipts class 0; satisfied frames are never pulled |
| R10 | GPS thinning 1 frame/s per flow | `radio.c:867-915` | type, source | RF application |
| R11 | FEC eligibility excludes time sync by type; time-sync TX watch on priority 254 | `Inc/radio_fec.h:39-73`; `radio.c:272-313`; `Src/telemetry.c:520-524` | type, priority | `timing_sensitive` hint |
| R12 | RX de-dup of ABORT, FLIGHT_STATE, VALVE/FLIGHT/ACTUATOR_COMMAND by (type, len, CRC32), 8 entries, 1 s | `telemetry.c:596-619`; `Inc/radio_turn_grid.h:53-95` | type, CRC | SEDSnet anti-replay (3.6) |
| R13 | beacon carries the Aborted flag and RF's FLIGHT_STATE; turn constants (30 % burst, 20 % beacon) | `Inc/radio_turn_grid.h:13-51`; `telemetry.c:791-806`; `radio.c:394-497` | FLIGHT_STATE (managed variable) | beacon v2; absolute 60 ms / 40 ms |

Already generic and kept: the scheduling class declarations on RF
(`telemetry.c:318-320`); the FLIGHT_STATE timesync step inhibit (application,
`timesync_step_policy.h`); the abort status push (`flight_state_cache.c`,
application).

## Appendix C. Arithmetic reference

```
host_us(n)  = ceil(n · 10,000,000 / 115,200)
air_us(n)   = ceil((n + 20k) · 8,000,000 / 64,000) + 7000·(k − 1),  k = ceil(n / 252)
span_us(n)  = 2000 + host_us(n) + 17,000 + air_us(n)
plan:       rf_next = P + 14 − 4;  st_open = 115 + 4 + 1 − 14;  rrls_dead = rf_next − 5
            rrls_open = floor((rrls_dead·1000 − span(A)) / 1000)
            st_dead = rrls_open + 9;  abort_latest = floor((st_dead·1000 − span(P)) / 1000)
```

| n | host_us | air_us | span_us |
|---|---|---|---|
| 21 | 1,823 | 5,125 | 25,948 |
| 40 | 3,473 | 7,500 | 29,973 |
| 100 | 8,681 | 15,000 | 42,681 |
| 80 | 6,945 | 12,500 | 38,445 |
| 120 | 10,417 | 17,500 | 46,917 |
| 156 | 13,542 | 22,000 | 54,542 |
| 183 | 15,886 | 25,375 | 60,261 |
| 200 | 17,362 | 27,500 | 63,862 |
| 205 | 17,796 | 28,125 | 64,921 |
| 248 | 21,528 | 33,500 | 74,028 |


The CRC-8 header adds 1 B per frame, and the RR marker goes, so every *n* in
the tables above is unchanged for station frames.

## Appendix D. Mapping of Rylan's answers (msg555, msg556)

| # | Answer | Where |
|---|---|---|
| 1 | 250 ms, 248 B pair, 200 B RRLS, RF burst 60 ms | 5.2 |
| 2 | free yields; worst ABORT wait about 331 ms accepted | 5.3 (bounds), 9 L1, 10 A1, 11 |
| 3 | keep the 96 B ABORT reason limit | 5.1 |
| 4 | no separate 13.0; fold into 12.0 | 3, Stage 1 |
| 5 | station command repeats stop at the ack, no safety exceptions | 6, A6, A7, A11, A12, 11 |
| 6 | `reliable_retransmit_ms` = 500 | L14, 11 |
| 7 | remove the radio HEARTBEAT skip | 6 |
| 8 | remove FLIGHT_STATE and the Aborted flag from the beacon | 4.4, L10, A9 |
| 9 | CRC-8 header | 4.1, L7 |
| 10 | direct station writes without the RR envelope | 4.1 |
| 11 | RRLS kinds → SEDSnet types later | 4.1, 13 |
| 12 | mixed fleets: doc only | 5.4 |
| 13 | A20 approved; re-origination on Exhausted only, keyed on the header stamp; no 256 trigger | 3.4, A20, A21, Stage 2 |
| 14 | SEDSnet discovers undeclared types and properties; the config is optional | 3.2, A17, A23, Stage 1 tests 2–5 |
| 15 | classes and burst exemption on all boards | 3.3, L12, L13, A18, A19, Stage 5 |
| 16 | RF may end its turn early | 5.3, L5 |
| msg556 | the ABORT stop lives in the GS application; forgeable until PQ | 1 rule 5, 4.4, 6, A22, Risks |

Earlier review mappings (revisions 2 and 3) are in commit 0e267d08.

## Appendix E. Revision 5 mapping

| Item | Where | Change |
|---|---|---|
| H-A forged or stale property merges | 3.2 merge rules, L16, A26, Stage 3 test | privileged properties come only from local declarations (allow-list) or the authenticated owner; only max waits merge; learned values expire |
| H-B automatic ABORT re-originated across Launch acceptance | 6, A24, Stage 3 test | never re-originated after acceptance; cancelled at auto-aborts-off |
| M-A untimed ABORT paths | A20 text, A25 (new, FC), Stage 2 test | the header stamp goes on the untimed paths; the FC needs the same change |
| M-B reliability before discovery | 3.2, L17, A23 | relays and consumers compile in the name, layout, reliable mode and class |
| M-C stop inputs | 6, A22, Stage 3 test | ack **and** latched status per owner; an ack alone is not latching |
| M-D A6 details | 3.4, A6 | R ≤ 125 ms, 20 retries, Rylan's explicit choice |
| LOW | summary, 5.3, L5, L14, 3.7, Stage 4, 5.3 | 391 ms; L5 today about 170 ms (+110); net RAM measured; collision trade-off stated; worst span 8.3 s |
| msg558 FEC | 11.1–11.4, OQ 4 | what exists, what the new design keeps, RAW vs FEC tables, burst caveat |

### Revision 6 (review of revision 5)

| Item | Where | Change |
|---|---|---|
| M1 FEC model assumptions | 11.2 | one symbol per air write; carried repair in its own modem packet; adaptive FEC assumed on; the partial-block delayed copy flagged; acked repairs dropped |
| M2 old merge-rule leftovers | 3.3, Stage 1 test 4 | rewritten to the H-A rule |
| M3 FEC rows | L18, A27 | own Launch and ABORT rows |
| M4 Launch span wording | 11.5 | "at 99 % for independent loss"; the exhaustion outcome stated (the Launch fails) |
| LOW owner set | 6 | VB, AB, FC (PB has no ABORT handler) |
| LOW per-window R | 3.4 | windows can be about 76 ms apart; occasional extra retransmit |
| LOW profile path | 11.1 | shipped `backend/comms/rfd-profile.json`; the optional low-latency profile has 1 retry |
| LOW carried repair after ack | 11.2 | wastes up to about 263 B; SEDSnet drops it |
| Rylan question list | 14 | added |
