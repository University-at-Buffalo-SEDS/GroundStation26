# Content-agnostic radio link (design note)

Status: **design only, for Rylan's approval.** Revisions 2 and 3 answer the
independent review and re-review; the mapping table is at the end. Nothing here is implemented,
built or flashed. Every Launch-path change and every ABORT-timing change is
listed in sections 9 and 10, each with before and after. Approved in scope by
Rylan (msg540 C and B), then refined by msg541 (the driver only schedules
frames on the air; SEDSnet does everything else), msg543 (adaptive, yield-based
turn-taking), msg544 (meshing with N nodes; multi-modulation) and msg549 (the
new LR2021 board has its own plan).

Companion document: [`lr2021-rf-driver-plan.md`](lr2021-rf-driver-plan.md),
the plan for the new LR2021 RF boards (bring-up, driver internals, PHY
profiles, the beacon, sleep, provisioning). This note is the generic redesign
for the station (GS), the RRLS role, today's RFD900x RF board and SEDSnet. The
LR2021 plan refers back here wherever the two overlap.

Read at: GroundStation26 `origin/dev` f07c1e0e, RFBoard26 `origin/dev`
61af977, SEDSnet `origin/main` 6b8f12a (11.0.0), the uncommitted SEDSnet 12.0
batch-levels work (`wt-sedsnet-latency`, `docs/design/batch-levels.md`
revision 4), the PQ design (`sedsnet-pq-crypto` f94f57c,
`docs/design/pq-crypto.md`), and the two research reports in the workspace
(`reports/Custom RF frontend mesh design.md`,
`reports/Radio MAC scheduling options.md`). The earlier inventory was made at
GS 0bc6d740 and RFBoard26 61af977. It is re-derived here from the current code
(appendices A and B), so item numbers may not match that list one for one.

All examples are synthetic. Byte counts come from the code and are worked out
by hand in the text. No number in this note comes from a build or a run.

---

## 0. Summary

**What changes.** The radio link stops reading SEDSnet content.

- **The radio driver schedules the air, and nothing else.** That covers the GS
  writer, the RRLS writer and RF's `radio.c` queue. It decides when the link
  may transmit and packs whole frames into air packets. It asks SEDSnet for
  "the next frame of at most N bytes" through a new **pull API**, and it never
  classifies, reorders, de-dups, thins, coalesces or repeats by content.
- **SEDSnet owns order, priority, batching, reliability, de-dup and the repeat
  mechanism.** It stays generic. Every per-type behaviour comes from the
  application's type declarations, as batch levels already do. The library's
  hard-coded `"ABORT"` and `*_COMMAND` names are removed (section 3.1).
- **The application owns the repeat policy and every stop rule.** That means
  the ABORT copy schedule, the Pilot rule, the AV-bay-shown stop, the RRLS
  repeat cancel and GPS thinning. These rules are unchanged; only their home
  moves.

**What the driver still reads, and why.** It reads three per-frame hints that
SEDSnet derives from the application's declarations (section 3.3):

- the link class, which says which slot rule applies;
- the relay-repeat bit, which lets the RRLS repeat without decoding;
- the timing-sensitive bit, which keeps the time-sync TX stamp exact.

The driver also reads a link-level node id and an end-of-turn flag in the new
radio header (section 4.1).

**The new turn plan (section 5).**

- **Period.** 250 ms, up from 200 ms. RF's burst is unchanged: 60 ms write
  window, air done by 115 ms.
- **Station window.** 106 → 200 ms. It holds the largest single-frame ABORT
  plus its FLIGHT_STATE=15: a 248 B budget, against a 205 B worst case for
  today's 96 B reason limit and 245 B for any ABORT that fits one 192 B SEDSnet
  frame.
- **RRLS slot.** 191 → 255 ms, with a 200 B budget, so it holds the RRLS's
  repeat of that ABORT.
- **Inside that fixed envelope, hand-overs adapt where they cannot lengthen
  a safety wait** (5.3).
  - Nodes mark their last frame "end of turn", or send a 5-byte YIELD.
  - A node that has yielded may still send Safety and Control frames in its
    own fixed window.
  - A successor starts early only once its predecessor's safety reservation
    has ended.
  - On the RFD this means only RF's early hand-back moves the station's
    start, so the gain is station uplink when RF is idle. On LR2021 profiles,
    where a reservation costs a few ms, an adaptive data region carries most
    traffic.
- **A lost yield costs only efficiency.** Every node keeps its fixed fallback
  start, so a lost yield can never deadlock the turn or cause a double
  transmission (section 5.4).
- **Admission is by actual size.** A frame that does not fit is never written
  over a deadline. The "oversize write may start at the window opening"
  exception is removed. Over-budget frames are refused and logged loudly.

**Results (section 11).**

- **First ABORT copy.** On air at most 310 ms after it is queued (today 260 ms
  in theory). In practice today, a real-size ABORT written late in the window
  can overrun into the RRLS slot or RF's next burst; this plan cannot.
- **ABORT at 99 %, 50 % loss.** Direct: 1.81 s (today 1.46 s). With the RRLS:
  1.40 s (today 1.10 s in theory, but today the RRLS can only repeat a
  real-size ABORT a turn late, so its real figure is worse).
- **FC ground timeout.** With every 500 ms HEARTBEAT kept on the radio, a 3 s
  timeout needs 5 consecutive losses (today, with the 1 s heartbeat skip, it
  needs 2). The chance per event at 50 % loss drops from 0.25 to 0.031.
- **Capacity.**
  - RF downlink: −20 % (3455 → 2764 B/s). The safety-preserving rules leave
    no RF tail on the RFD (5.3). Revision 1's +9 % estimate is withdrawn.
  - Station uplink: +11 % with an RRLS (1070 → 1188 B/s) and +20 % without one
    (1570 → 1890 B/s).
- **Launch.** Its worst-case wait for a station window grows by 50 ms. Its
  frames are ordered by declarations instead of the driver's content rules.
  - SEDSnet 13.0 also changes how ABORT, FLIGHT_STATE and command types are
    declared on every board, over CAN and the umbilical too. A missing
    declaration fails the build.
  - Every change is listed in sections 9 and 10.

---

## 1. Rules this design must keep

From Rylan (msg540, msg541, msg543, msg544 and earlier decisions):

1. **Radio link independent of SEDSnet traffic.**
   - No radio or link component decodes SEDSnet types or payloads, or alters
     frames because of them. That covers the GS radio driver, slot grid, turn
     scheduler, RRLS relay and RF board radio queue.
   - The driver schedules frames on the air (turn plan, slots, air timing,
     framing, link-level FEC, capacity, PHY profile) and pulls the next frame
     SEDSnet hands it.
2. **SEDSnet stays generic.**
   - No application types are hard-coded in the library. It exposes generic
     per-type properties (scheduling class next to local priority, batch
     level, link class, relay repeat), and the application declares them per
     type.
   - Order of dispatch, batching, priority, urgency, de-dup, anti-replay,
     reliable delivery and repeats are SEDSnet's. The repeat schedule and stop
     rules are the application's.
3. **The whole stack updates together.** GS, RRLS, RF firmware and SEDSnet
   move at once. Breaking wire changes are allowed, with no old/new interop.
4. **Launch path frozen.** Every change is spelled out (section 9):
   - A manual abort always goes through.
   - An automatic abort is never sent after launch.
   - No needless repeats: SEDSnet delivery goes first; resend only after it
     gave up or the board was away; stop at the ack; no ABORT repeats after
     Pilot is due.
   - A lost client never causes an automatic ABORT.
   - Link loss: AB closes at once; VB aborts after 10 s, or at once on
     continuity loss.
5. **Throughput and latency first (msg543).**
   - Uplink whatever SEDSnet hands over as fast as the air allows.
   - Pack several frames per air packet.
   - Hand the channel back early when idle, and use unused slot time.
   - Keep the hard bounds the safety analysis needs.
6. **Meshing (msg544).** N radio nodes, hidden nodes, join and leave, and
   fairness. Routing stays in SEDSnet.
7. **Nothing flashed, no hardware touched.** This is a document.

---

## 2. What reads content today

Appendix A lists 28 GS items (G1–G28) and appendix B lists 13 RF items
(R1–R13), each with file and line and its replacement. In short:

- **GS driver.**
  - It identifies ABORT by peeking the SEDSnet type through a side-transport
    peeker (G1), and FLIGHT_STATE=15 by unpacking the payload (G2).
  - Around those two it builds:
    - first-write bypass (G3);
    - safety-slot admission (G4);
    - jittered re-sends (G5);
    - per-turn gap copies, sticky until confirmed (G6, G7);
    - the +110/+220 ms FLIGHT_STATE copies (G8);
    - the owed FLIGHT_STATE riding every copy (G9);
    - the AV-bay-shown stop (G10);
    - the Pilot drop (G11);
    - SDK-pending retirement (G12);
    - one-ABORT-per-window absorption (G13);
    - the ABORT+FLIGHT_STATE pair write (G14).
  - It also lanes frames by type: ABORT, operator commands, receipts, time
    sync, discovery, HEARTBEAT (G19, G22–G24).
  - It classifies heard air by SEDSnet source address (G25).
  - It excludes types from FEC (G21).
- **RRLS.**
  - It recognises the station's ABORT by decoding the frame, and repeats it
    (G15).
  - Its egress window admits ABORT by type (G16).
  - Its relay queue orders by decoded type: GPS at 255, ABORT at 254 (G27).
- **RF `radio.c` / `telemetry.c`.**
  - It ranks frames by type in its priority and class tables (R2).
  - Its queue policy:
    - stale drop at 1.5 s (R3);
    - same-flow replacement keyed on type and sender (R4);
    - eviction (R5);
    - a control reserve (R6);
    - retry suppression (R7);
    - a 7:1 control/FIFO dequeue (R8).
  - It parses ACK payloads (R9).
  - It thins GPS frames (R10).
  - It excludes time sync from FEC by type (R11).
  - It de-duplicates RX by type, length and CRC (R12).
  - Its beacon carries FLIGHT_STATE (R13).

**Two defects in the current plan.** These are the reason for Rylan's item B.

- **The safety budgets are out of date.** `slot_grid.rs:65-68` budgets the
  ABORT pair at 120 B and the RRLS slot at 88 B (ABORT "79–81 B"). But
  `MAX_ABORT_PAYLOAD_BYTES` = 96 (`telemetry_task/commands.rs:245`) allows a
  real ABORT of about 150 B (worst varints 156 B) and a pair of about 183 B
  (bound 205 B). The arithmetic is in section 5.1.
- **Admission checks the budget, then writes the actual bytes.**
  `safety_slot_open` checks the 120 B budget (`rfd_capacity.rs:256-270`), then
  the writer sends the real frames. A real pair admitted late in the window,
  or an RRLS repeat of a real ABORT, runs past its deadline into the next
  node's air.
- **Oversize writes may overrun.** A write larger than the whole window may
  start at the window's opening and run past the deadline
  (`rfd_capacity.rs` `fits` comment; `docs/backend/radio-slot-grid.md`). That
  is a silent overrun by design.

---

## 3. SEDSnet changes

Target: **SEDSnet 13.0.0** on top of 12.0 (batch levels). It is a major
version because section 3.1 changes behaviour for types the application does
not declare. Each feature is gated, so boards pay only for what they use. The
FC has no radio side and enables none of the link features, so **the FC
neither builds nor runs any of this code**. The only change on the FC is that
string checks become a table lookup (section 3.1), which is no slower.

### 3.1 Remove the hard-coded application names

| Today (origin/main 11.0.0) | Replacement (generic, declared per type) |
|---|---|
| `src/router/forwarded_receipts.rs:355,376`: `complete_reliable` refuses ABORT | the type property `never_force_complete` |
| `src/router/reliable_timeouts.rs:292`: ABORT is never silently completed on exhaustion | the type property `exhaustion_reported` (urgent-class types keep it implicitly, as today) |
| `src/router/routing_api.rs:298`: ABORT routing special case | the type property `route_to_all_known_sides_when_unrouted` (generic "deliver on every side that has ever carried this endpoint") |
| `src/config/shared.rs:73-76` `batch_exempt_type`: `"ABORT"`, `"COMMAND"`, `*_COMMAND`, schema priority ≥ `COMMAND_SCHEMA_PRIORITY` | the type's batch level (12.0): `BATCH_MAX_WAIT_IMMEDIATE` for whatever the application wants unbatched; no name or priority rule |

**A missing declaration must fail loudly** (review H4). SEDSnet cannot name
ABORT, because the library stays network-generic. So the check lives in the
application:

- **The SEDS schema file** gets a `required_properties` block: for example
  ABORT requires never_force_complete, exhaustion_reported,
  route_to_all_known_sides_when_unrouted, class −2 and IMMEDIATE.
- **Each repository's schema code generation** (the board build.rs and the
  GS generator) **fails the build** when a listed type lacks a listed
  property.
- **SEDSnet's part is generic.** It offers
  `validate_required_properties(&[(type, PropertySet)])` with no names in it.
  Boards also call it at start-up, and on failure raise a fault that blocks
  arming.
- **A GS deployment lint test** compares the generated configuration of every
  board repository against the schema file.
- So an ABORT that is named in the schema but undeclared can never ship.

Each property is a bit in the per-type metadata the schema already carries,
like the 11.0 scheduling class and the 12.0 batch level. It is declared in
JSON, at run time, or in the embedded build.rs sparse table, and it is not part
of the schema identity. The SEDS application declares ABORT with all four.
Without a declaration, ABORT would lose its special handling, which is why
this is a major version. The SEDS schema declares it in the same release.

### 3.2 Scheduling class: order inside the urgent band

11.0 already has `set_type_scheduling_class(ty, i8)` (`src/message_meta.rs:307`;
C `seds_dtype_set_scheduling_class`). A class below 0 is urgent and is
scheduled at 255. RF and the gateway already put ABORT and FLIGHT_COMMAND at
−1 (`RFBoard26 telemetry.c:318-320`, `gateway-board26 telemetry.c:423-424`).

13.0 adds one rule: **inside the urgent band, a lower class goes first** (−2
before −1), then ties by queue order. The application then declares the order
Rylan approved, "ABORT beats an old Launch" (msg on the four approved Launch
changes):

| Type (SEDS application) | scheduling class | link class | batch level | other |
|---|---|---|---|---|
| ABORT | −2 | Safety | IMMEDIATE | never_force_complete, exhaustion_reported, route_to_all_known_sides_when_unrouted, relay_repeat_allowed |
| FLIGHT_STATE | −1 | Control (Safety when sent as an ABORT companion, section 3.4) | IMMEDIATE | |
| FLIGHT_COMMAND, VALVE_COMMAND, ACTUATOR_COMMAND | −1 | Control | IMMEDIATE | |
| receipts, time sync, discovery (SEDSnet's own) | 0 (SEDSnet network control) | Control | IMMEDIATE | time-sync types: timing_sensitive |
| HEARTBEAT | 1 (data, schema priority 255) | Normal | IMMEDIATE (review M1: a 250 ms max wait would widen the latency spread to about 530 ms, and m = 4 losses would then reach 3030 ms) | latest_value (a newer one replaces an unsent older one) |
| BOARD_RECOVERY_REQUEST | 1 | Normal (Control per send during the Abort readback, section 3.4) | IMMEDIATE | |
| GPS_DATA, GPS_NAV | 1 | Normal | per app | |
| bulk telemetry | 1 | Bulk | "long" level | |

These are declarations in the SEDS schema and board code, not in the library.

**Where the classes apply** (review H4). A scheduling class is set per
router, so each board declares its own. To keep VB, AB, FC and PB unchanged:

- **ABORT at −2 and FLIGHT_STATE at −1** are declared only on the GS, RRLS,
  RF and gateway routers.
- **VB, AB, FC and PB** keep today's classes: ABORT and FLIGHT_COMMAND both
  at −1 (VB `telemetry.c:610-611`, AB `567-568`, PB `224-225`, FC
  `410-411`).
  - There, "lower class first" changes nothing (both are −1), and ABORT and
    Launch tie by queue order, as today.
  - **"ABORT beats an old Launch" holds on GS, RRLS, RF and gateway only.**
- **The urgent-band exemption from the priority-burst cap** (3.5) is a router
  option, `urgent_burst_exempt`. It is enabled on the GS, RRLS, RF and
  gateway only. All seven routers declare urgent classes, so an ungated
  exemption would reach VB, AB, FC and PB too (open question 15).
- **On every board**, the batch levels and ABORT protections that replace
  today's name rules (3.1) are declared so that they reproduce today's
  behaviour.
- Rows L11–L12 and A17–A19 list these changes.

### 3.3 Link hints

Each pulled frame carries a 1-byte `LinkHints`, computed by SEDSnet from the
type declarations and the send options, never from the payload:

| Bits | Field | Who reads it | Why the driver needs it |
|---|---|---|---|
| 0–1 | `link_class`: 0 Bulk, 1 Normal, 2 Control, 3 Safety | the driver; the RRLS relay queue (in the radio header) | Safety frames must end by the shared deadline: they are never placed in the "alone" extension past the RRLS's slot, and they never carry trailing FEC repairs in their modem packet. The RRLS relay orders forwarded frames by class without decoding them. |
| 2 | `relay_repeat` | the driver (sets the header bit) | lets a standby RRLS repeat the frame without decoding (4.4) |
| 3 | `timing_sensitive` | the driver | no FEC repair or other bytes behind it in the same modem packet, and the TX-complete stamp is reported (today R11 on RF and `radio_fec::carries_time_sync` on GS decode the type) |
| 4 | `retransmission` | the driver | in heard-gap mode only (grid not locked), a retransmitted frame starts at a random 0–20 ms into the gap, so successive copies never sit at one phase of RF's turn (today G5 does this for ABORT only) |
| 5–7 | reserved | | |

**Why the driver needs hints at all, when SEDSnet already orders frames.**
Ordering alone does not tell the driver where in the turn a frame may go, and
the RRLS cannot repeat or order relayed frames without some marker. The hints
are generic properties the application declared. The driver never learns a
type.

### 3.4 Per-send options, repeats and companions

```rust
pub struct SendOptions {
    /// Override the type's link class for this send (the Abort readback queries).
    pub link_class: Option<LinkClass>,
    /// Re-offer this packet's bytes at the first pull of every new link window
    /// on `sides` until cancelled or the deadline passes. Copies are byte-identical
    /// (same origin epoch/seq), so receivers' anti-replay drops all but the first.
    pub repeat: Repeat,          // Repeat::None | EachWindow { until, reoriginate } | AtOffsets([u16; 4]) (fixed array: no_std queue)
    pub relay_repeat: bool,      // set the relay-repeat hint on every copy
    /// Pull this packet in the same write right after `leader` (if it fits).
    pub companion_of: Option<TxHandle>,
    /// Send on this side even with no route (generic; replaces the GS raw injector).
    pub force_side: Option<RouterSideId>,
}
pub enum RepeatUntil { Cancel, DeadlineMs(u64), Delivered }
impl Router {
    pub fn tx_queue_with(&self, p: Packet, o: SendOptions) -> TelemetryResult<TxHandle>;
    pub fn cancel_repeat(&self, h: TxHandle);
    /// Event stream (callback, or poll for no_std): Delivered{handle, owner},
    /// AllOwnersAcked{handle}, Exhausted{handle, owners_pending}, RepeatEnded{handle}.
    pub fn set_delivery_listener(&self, f: impl Fn(DeliveryEvent) + Send + Sync);
    pub fn take_delivery_events(&self, out: &mut Vec<DeliveryEvent>);
}
```

C: `seds_router_tx_queue_with(r, pkt, const SedsSendOptions*, uint32_t* handle)`,
`seds_router_cancel_repeat`, `seds_router_take_delivery_events`. Python mirrors
them.

Rules inside SEDSnet:

- **One copy per window.** A repeat copy is re-offered once per window id: the
  driver calls `link_begin_window` (3.5) at each window it owns. A SEDSnet
  reliable retransmit of a packet that already went in this window is absorbed:
  it counts as this window's copy (the write), not as reliable delivery. This
  is what G13 does today, but generically for every packet.
- **Re-origination of long repeats** (review H3).
  - RF's replay window (512 entries embedded, `tuning.rs:117`) counts the
    station's newer originations. A copy whose origin sequence falls below
    the window floor is dropped as stale, with no delivery and no receipt
    (`rx_item.rs:401-405`).
  - So byte-identical copies repeated for longer than about 512 station
    originations would be dropped at an RF that never got an earlier copy.
  - **Recommended trigger: Exhausted only.** `EachWindow` re-originates when
    the reliable send reports Exhausted, that is, once SEDSnet has given up.
    That keeps the no-needless-repeats rule.
    - It takes a new origin and reliable sequence, and retires the old
      pending state.
    - **It keeps the original header timestamp** (time_epoch + timestamp).
      So `board_recovery_manual_time_retired` still retires a copy that
      lands after a Reset, and boards can tell it is the same Abort.
    - Every copy is then less than one reliable span (4.8 s at the station's
      400 ms × 12) past its origination. The stale drop needs more than 512
      station originations inside that span, which is over 100 per second.
      The station counts its origination rate and logs loudly above 50 per
      second.
  - **Optional extra trigger** (open question 13): re-originate also after
    `reoriginate_after` = 256 originations. That re-sends before SEDSnet has
    given up, so it is **an exception to the no-needless-repeats rule** for
    Rylan to decide. It is not needed at the station's rates.
  - **A re-originated ABORT is a new delivery, and it is not a no-op on VB
    and AB today** (re-review H3).
    - VB `thread_comm_request_manual_abort_original_utc`
      (`ValveBoard26 Core/Src/thread_comm.c:842-853`) calls
      `thread_comm_latch_abort_locked(1, …)` every time. With
      `new_manual_intent = 1` this bumps `g_thread_comm_recovery_epoch`
      even when already latched (`:175-183`), resets the safety report,
      re-runs `g_manual_stop_apply` and invalidates older queries and
      tickets.
    - AB does the same (`ActuatorBoard26 thread_comm.c:702-715`).
    - Each re-origination would make readback or recovery requests that
      carry `expected_abort_epoch` stale, which risks a livelock under loss.
  - **Required VB/AB firmware change (A20):** when the board is already
    latched by a manual ABORT with the **same original UTC timestamp**, a
    re-delivered ABORT is acknowledged but does not bump the epoch, reset the
    report, re-apply the stop or invalidate tickets. A manual ABORT with a
    new timestamp (a real new press) behaves as today.
    - Without A20, re-origination must stay off. A long blackout could then
      lose the repeated ABORT at RF to the stale drop.
- **Companions.** A companion is pulled right after its leader in the same pull
  batch when it fits. Its link class is raised to the leader's class for that
  write only. This is the ABORT + FLIGHT_STATE=15 pair (G9, G14).
- **No retransmit while the original is queued.** SEDSnet does not queue a
  retransmit of a frame whose original copy has not been pulled yet. Today RF
  enforces this by byte compare (R7).
- **Rate-limited re-receipts.** A duplicate dropped by anti-replay is
  re-receipted at most once per (origin, seq) per R. R is configured per side
  to **under half the shortest retransmit interval of any sender on that
  side** (review M3): station 400 ms → R ≤ 200 ms; the boards' 200 ms default
  → R ≤ 100 ms; default R = 90 ms. A retransmit that follows a lost receipt
  then always gets a fresh receipt. This is new. Without it, the per-window ABORT copies (4 per second) would
  each draw a fresh receipt on RF's downlink.
- **Delivery events.** These are new as callbacks and in C. Today the GS polls
  `export_reliable_pending_stats` (G12) and the leased side's `Retired` (Rust
  only). Events give the application "stop at the ack" per board and per
  packet.

### 3.5 The pull API

The router keeps its push sides for wired links. A radio side registers as a
**pull side**:

```rust
// Registration (feature "link-pull").
let side = router.add_side_pull("radio", RouterSideOptions { max_frame_bytes: 192, .. });

// One link window (the driver owns the air from now until `deadline_ms`).
router.link_begin_window(side, LinkWindow { id: turn_seq, budget_bytes, deadline_ms });

// Pull: the first frame in SEDSnet's order whose size <= max_bytes, or None.
pub fn link_pull(&self, side: RouterSideId, max_bytes: usize, now_ms: u64,
                 mode: PullMode) -> Option<PulledFrame>;
pub enum PullMode {
    /// Only frames that are due: an IMMEDIATE level, a batch at its deadline or
    /// full, a repeat copy owed in this window.
    Due,
    /// The window would otherwise idle: also release batched frames before their
    /// deadline (12.0's pull-in, triggered by a link opportunity).
    Opportunistic,
}
pub struct PulledFrame { pub bytes: PackedWriteLease, pub hints: LinkHints, pub handle: PullHandle }

// Fill one air write: up to max_frames frames, total <= max_bytes.
pub fn link_pull_batch(&self, side, max_bytes, max_frames, now_ms, mode,
                       out: &mut heapless::Vec<PulledFrame, 16>) -> usize;

// What the driver needs to plan without pulling.
pub fn link_ready(&self, side, now_ms) -> LinkReady; // { due_bytes, next_due_ms, highest_class }

// Outcome of each pulled frame.
pub fn link_report(&self, side, h: PullHandle, o: LinkOutcome);
// LinkOutcome::OnAir { tx_complete_us } | Refused (back to SEDSnet, same order) | Lost
```

- **Async (std, feature `link-pull-async`).**
  `async fn link_pull_wait(&self, side, max_bytes) -> PulledFrame` waits on a
  notify. The notify fires when an IMMEDIATE frame is queued, a batch level
  reaches its deadline, or a repeat copy falls due.
- **Embedded.** A poll call plus `link_ready().next_due_ms` for the RTOS
  timer.
- **C.**
  - `int32_t seds_router_link_pull(SedsRouter*, uint32_t side, uint8_t* buf, size_t cap, size_t max_bytes, uint64_t now_ms, uint8_t mode, SedsLinkHints* hints_out, uint32_t* handle_out)`.
    It returns the length; 0 means nothing fits; a negative value is an error.
  - Also `seds_router_link_pull_batch`, `seds_router_link_begin_window`,
    `seds_router_link_ready`, `seds_router_link_report`.

**Order.** The pull order is SEDSnet's own:

1. scheduling class (urgent band by class value, then network control, then
   data);
2. schema priority;
3. queue age, with the existing bounded priority burst (`MAX_PRIORITY_BURST`
   = 8, `queue_items.rs:395-399`) so lower bands are never starved.
   - **The urgent band is exempt** (review M4). An urgent frame is never held
     back behind an old low-priority one.
   - Urgent traffic is a handful of types, and their repeats are capped at one
     per window, so lower bands cannot starve.

Batch levels decide which frames are *due*; the pull mode decides whether
not-yet-due frames may go early.

**When nothing fits.** `link_pull` returns None and the frames stay queued,
with a "deferred for size" counter per class. A head frame larger than
`max_bytes` lets a smaller later frame go in this window, but it is pinned:
at the next window's first pull nothing passes it. Every frame on a radio side
is at most `max_frame_bytes` (192 B; SEDSnet chunks larger ones), and every
window's empty capacity is larger than 192 B plus the link header (section
5.2), so a pinned frame always leaves at the next window. No frame starves.

**Refusal.** A frame the driver cannot place (UART busy, window closed while
it waited) goes back with `Refused` and keeps its place. Nothing is dropped
silently.

### 3.6 Anti-replay replaces the radio de-dup

Every application type (id 0 or above 18) carries the origin epoch and
sequence on the wire (`wire_format.rs:107`). The router's replay window
(`src/router/replay_window.rs`; 512 entries embedded) already drops byte copies
of the same origin and sequence. The station's copies, the RRLS's repeats and
SEDSnet's own retransmits are all byte-identical with the same origin
sequence, so the RF router delivers the first and drops the rest. That
replaces R12 (RF's type, length and CRC filter, 1 s window) with something
stronger: no type list, and a window of 512 packets instead of 8 entries and
1 s.

### 3.7 Feature gates and size

| Feature | Contents | Who enables it |
|---|---|---|
| `link-pull` | pull side, windows, hints, refusal, size deferral | GS (std), RRLS (std), RF board, new LR2021 boards |
| `link-pull-async` | the async wait | GS, RRLS |
| `link-repeat` | `Repeat::EachWindow/AtOffsets`, companions, one-copy-per-window, re-receipt rate limit | GS, RRLS (cancel only), RF board (for RF's own app repeats, if any) |
| `delivery-events` | delivery event queue and callback | GS, RRLS, boards that need "stop at the ack" |
| (core) | type-property bits replacing the name checks (3.1), class order in the urgent band (3.2) | everyone; no extra code on the FC beyond a table lookup |

**Embedded cost estimate**, by hand and not measured:

- **Pull side.** Replaces the push callback path for that side, so it adds no
  queue. The pull walks the existing deque, so the extra code is small.
- **Repeat table.** 4 entries × (handle 4 B + window id 4 B + flags 4 B +
  offsets 8 B) = 80 B, plus the retained frame bytes, up to 4 × 192 B =
  768 B. So about 850 B of RAM on a board that enables `link-repeat`.
- **Delivery event ring.** 8 × 16 B = 128 B.
- **FC.** Unchanged in size and speed: no link features enabled. Rule:
  SEDSnet FC speed first.

---

## 4. The link layer

### 4.1 Framing v2 (RF ↔ GS ↔ RRLS, UART to the RFD900x)

**Today.** `[sync0 sync1][len u16 LE] payload`:

- `A5 5A` for data, `A6 5B` for commands (beacon, RS windows, RR command
  frames) and `A7 7A` for ASCII (`radio.c:25-33`, `comms.rs:84-91`).
- RF accepts len 1..1024 (`radio.c:2664-2670`). The GS accepts len ≤ 4096
  (`STREAM_PACKET_MAX_SIZE`).
- There is no outer CRC. RF checks the inner SEDSnet or RR CRC32
  (`radio.c:2706-2723`).

**v2:**

```
byte 0   sync0:  B5 = SEDSnet frame, B6 = link-own frame, B7 = ASCII/diagnostic
byte 1   sync1:  0 1 0 E  r n n n
                 E   = end of turn (this is the sender's last frame this turn)
                 r   = reserved 0
                 nnn = link node id (0 = root/RF, 1 = GS, 2 = RRLS, 3..7 mesh nodes)
byte 2-3 len/flags, u16 LE:
                 bits 0-10  payload length 1..2047 (RF's buffer is 1024; the
                            RFD MTU is 252, so 11 bits are ample)
                 bits 11-12 link class (from LinkHints)
                 bit  13    relay repeat
                 bit  14    reserved 0
                 bit  15    even parity over bits 0-14 of this word and bits 0-7 of byte 1
payload  the SEDSnet frame (B5) or the link-own message (B6), carrying its own CRC32
```

- **Why new sync values.** The length field changes meaning. A stray old/new
  pairing on the bench must fail as "unknown sync" with a log line, not
  misparse a length. Breaking wire changes are allowed. Byte 1's fixed
  `010` prefix keeps the sync pair recognisable for resynchronisation.
- **Why the node id goes in byte 1.** Turn gating needs "who sent this"
  (RF/AV bay, GS, RRLS). Today that comes from the SEDSnet source address
  (G25) and the RR kind. The node id costs no byte.
- **Why parity, not a CRC.**
  - The payload already carries a CRC32, but it does not cover the header bits.
    The parity bit catches any single flipped bit in the node id, the flags or
    the length; the frame is then dropped like any corrupt frame.
  - Two flipped bits are not caught. The worst outcome is a wrong class on the
    RRLS relay queue (harmless) or a stray relay-repeat bit. The RRLS then
    repeats one frame for at most its 1 s hold; RF drops the copies by
    anti-replay, so the cost is air only.
  - A header CRC-8 would cost 1 B per frame, about 100 B/s at 20 frames per
    turn. Open question 9.
- **The RR envelope (GS ↔ RRLS).**
  - Today the station wraps every SDK write in an RR envelope: kind 5
    AV_BAY_DATA or 2 UP_DATA, a 1 B marker when self-checked. The RRLS uses
    the kind to tell direction and source.
  - In v2 the node id gives the source, so **the station's direct writes go
    unwrapped (−1 B per frame)**. The RR envelope survives only inside B6
    link-own frames, as the mesh protocol: HEALTH, READY, BUDGET/RF-profile
    control, relay kinds 1–4, and the RRLS's own kinds (POSITION, VOICE,
    SETTINGS, HOST_CONTROL, STATION_STATE).
  - The 0xE0–0xFF first-byte reservation in SEDSnet (`side_transport.rs`)
    stays as a guard, but no longer carries meaning on the radio.
  - Relayed SEDSnet frames (kinds 1–4) keep the original link class and
    relay-repeat bits: the relay copies them into its own header.
- **The legacy LoRa "RS" scheduler window frames** (`radio.c:2703-2705`) are
  removed. They are unused with the grid.

### 4.2 The pull loop and link-level packing

On each check (every 1 ms grid tick, or on a ready notify) the driver works
out:

```
room = bytes that still end on air by the window's deadline (WindowCursor, exact
       RFD timing: UART, S6, setup, air per modem packet)
```

It then calls `link_pull_batch(side, min(room, MTU − header), 16, now, mode)`
and writes the frames back to back in **one UART write**. The RFD900x joins
bytes that arrive within S6 into one air packet of at most 252 B, so one write
is one air packet, and several SEDSnet frames share one packet's 20 B of air
framing and its 4–7 ms setup. This is link-level packing of whole frames. It
is independent of SEDSnet's batch levels and compact bundles (which decide
*what* is handed over) and needs no decoding.

**Mode.** `Due` first. If the write still has room and the window would
otherwise idle, `Opportunistic` (throughput first, msg543).

**Placement rules:**

- **Safety frames** go only where they still end by the shared deadline
  (station 200 ms, RRLS 255 ms), never in the alone extension.
- **Air past the shared deadline** (station, no RRLS heard) is only in a modem
  packet of its own, as today. An unheard RRLS can then cost only that packet.
- **No write ever ends after its window's deadline.** If even the smallest due
  frame does not fit, nothing is written; the driver yields (5.3). A frame
  whose size exceeds every window it could ever get is impossible by
  construction (3.5). If it ever happens (a misconfiguration), the frame is
  refused back to SEDSnet with an error and a rate-limited `log::error!` /
  RF fault counter naming its size and the window. It is never written over
  the deadline.

### 4.3 RRLS: relay and repeat without decoding

- **Relay** (takeover or relay role). The relay forwards opaque frames. Its
  queue orders them by the header's link class, then age. Today it decodes the
  type and gives GPS 255 and ABORT 254 (`mesh_ingress.rs:6-45`, G27). GPS loses
  its special rank: GPS's link class is whatever the application declares
  (Normal).
- **Repeat** (standby role, locked grid).
  - The RRLS driver keeps the last heard station frame that had the
    relay-repeat bit (opaque bytes), with the time it was heard.
  - In its own slot, once per turn, it writes that frame again while a station
    copy with the bit was heard within the last 1000 ms
    (`RRLS_ABORT_REPEAT_HOLD_MS`, unchanged).
  - **The stop is driven by the station clearing the flag.** Once the station
    stops sending copies with the bit, the RRLS stops within 1 s.
- **The RRLS application can also cancel at once** (`link.cancel_relay_repeat()`):
  - when its router sees RF, FC and PB all report Aborted (today's
    `AV_BAY_ABORT_SHOWN` stop, G10, now read by the application through its
    own SEDSnet router);
  - when Pilot is open (`abort_after_pilot::ended()`, G11).
- **Its own operator's ABORT.** The 10 s ABORT-only egress window becomes a
  generic "egress allowlist by link class": a listening RRLS may transmit
  Safety-class frames for 10 s after its operator's Abort. It no longer
  recognises ABORT by type (G16).
- **Rejected alternative.** Having the RRLS's SEDSnet router re-send the
  station's ABORT through a generic relay rule was considered and rejected:
  - a listening RRLS's router does not transmit by design;
  - the repeat must be byte-identical (same origin sequence) for anti-replay;
  - opaque repetition at the link gives both for free.

### 4.4 Beacon v2

Today the beacon is `52 42 01 seq flags state`, 6 B in an `A6 5B` frame.
Flag bit 1 means "Aborted", and the state byte is RF's cached FLIGHT_STATE
(`radio_turn_grid.h:15-39`, `slot_grid.rs:352-375`).

**v2.** A B6 link-own frame from node 0 carrying
`52 42 02 seq flags table`:

- `seq`: the turn sequence (network ms / 250, low byte).
- `flags`: bit 0 locked; bit 1 profile-commit pending (LR2021 plan); the
  other bits reserved.
- `table`: the phase table, a bitmap of node ids RF lists as present (5.5).

**The flight state and the Aborted flag are removed.** On the GS they were
informational only: the Abort is confirmed from the boards' own reports
(`air_turn::abort_sticky_owed`). The station already gets RF's FLIGHT_STATE
from RF's SEDSnet reports. Removing them is listed in section 10 (A9).

---

## 5. The new turn plan

### 5.1 Frame sizes (by hand)

An ABORT is a canonical SEDSnet frame (layout in `wire_format.rs:129-164`):

| Field | Bytes |
|---|---|
| flags | 1 |
| type | 4 (hashed id `0x10000 \| fnv`, `schema_identity.rs:75`) |
| source address | 1–5 |
| endpoints | the ABORT list of 7 (`ABORT_ENDPOINTS`, `commands.rs:259-267`): count + 7 ids |
| timestamp | 6 (Unix ms) |
| reliable header and contract | end-to-end ABORT: flags + seq + ack + contract with sender hashes |
| origin | 4 |
| payload | reason text, ≤ 96 (`MAX_ABORT_PAYLOAD_BYTES`) |
| CRC32 | 4 |

The frame measured in `abort_pair_fits_the_station_window_and_the_abort_fits_the_rrls_slot`
was 79 B with UART header and RR marker, for a short reason. The worst case
used in this plan, from the earlier inventory, is about 150 B with a 96 B
reason, and 156 B with the largest varints. FLIGHT_STATE=15 with its reliable
header is 33 B (bound 49 B). So the pair is about 183 B (bound 205 B).

In v2 the station's direct frames lose the 1 B RR marker. The plan still uses
the bounds above, which leave 1 B of slack.

**Per-frame accounting for the 248 B pair budget** (review M5). Each SEDSnet
frame in a write carries its own 4 B v2 header.

| Item | Bytes |
|---|---|
| ABORT: largest single radio-side SEDSnet frame | 192 |
| its v2 header | 4 |
| FLIGHT_STATE=15 SEDSnet frame (bound) | 45 |
| its v2 header | 4 |
| **pair** | **245** (3 B under the 248 B budget) |

- The inventory's 33 B / 49 B FLIGHT_STATE figures include the UART header
  and the RR marker. That makes the frame itself about 44 B, under the 45 B
  bound.
- If fail-first test 2(a) measures a larger frame (bound 49 B without the
  header), the pair is 249 B and the budget becomes 252 B. span(252) =
  74,876 µs, and the latest open stays ⌊(200000 − 74876)/1000⌋ = 125. So
  nothing else in the plan changes.

**Sizing for "no reason-text cap."**

- The radio sizes its safety budgets for **any ABORT that fits one SEDSnet
  frame on the radio side**: 192 B (`RADIO_SIDE_MAX_FRAME_BYTES`) + 4 B link
  header = 196 B. The pair is 196 + 49 = 245 B.
- So the radio imposes no text limit of its own. The application's existing
  96 B rule stays, because it keeps the ABORT in one frame (no chunking), not
  because of air time. Whether to drop it is open question 3.
- Budgets: **station pair 248 B, RRLS slot 200 B.** That is 43 B and 44 B over
  the 96 B-reason bounds, and 3 B and 4 B over the single-frame maxima.

**Why today's 200 ms plan cannot hold these.** Use the RFD timing from
`mac_policy::RFD900X_ASYNC`:

- one write of *n* B into an idle modem spans 2 ms (check to first bit) +
  *n*·86.806 µs (UART) + 10 ms (S6) + 7 ms (setup, 4 + 3 jitter) + air;
- air = (*n* + 20·*k*)·125 µs + 7 ms·(*k*−1) for *k* = ⌈*n*/252⌉ modem packets;
- for one packet, span(*n*) ≈ 21.5 ms + 0.2118 ms·*n*.

Spans, computed exactly with `Phy::write_span_us`:

| n (B) | span (µs) |
|---|---|
| 120 (today's pair budget) | 46,917 |
| 156 (ABORT bound) | 54,542 |
| 183 (real pair) | 60,261 |
| 200 (new RRLS budget) | 63,862 |
| 205 (pair bound) | 64,921 |
| 248 (new pair budget) | 74,028 |

The ground time a turn offers between RF's last air and RF's next air, after
the guard terms of `mac_policy::plan`, has to hold both of these:

- the station's pair, plus a margin M in which a new Abort still goes at once;
- the RRLS's slot.

The constraint is

```
period ≥ rf_air_end − 23 + span(A) + span(P) + M     (ms; 23 = 9 + 14 of guards)
```

With today's RF (`rf_air_end` 115) and M = 20 ms:

| Budgets (pair P / RRLS A) | required period |
|---|---|
| 205 / 156 exact bounds | 92 + 64.9 + 54.5 + 20 = 231.4 ms |
| 212 / 164 bounds + small margin | 234.6 ms |
| 248 / 200 single-frame maxima | 249.9 ms |

Today's 200 ms gives 200 + 23 − 115 = 108 ms for span(A) + span(P) + M:

- the 88 B and 120 B budgets use 40.1 + 46.9 = 87.0 ms, which leaves M ≈ 21 ms (today's 20 ms immediate window);
- the real sizes (156 B repeat, 183 B pair) need 54.5 + 60.3 = 114.8 ms, more than 108 ms even with M = 0.

**What happens today with real sizes.**

- *The RRLS repeat overruns into RF's next burst.* An RRLS repeat of a 156 B
  ABORT from its 164 ms opening ends at 164 + 54.5 = 218.5 ms, which is
  8.5 ms into RF's next air (210 ms).
- *A late station pair overruns into the RRLS slot.* A real 183 B pair
  admitted at 126 ms (the latest open for the 120 B budget) ends at 186.3 ms.
  That is 13.3 ms past the station deadline (173 ms), into the RRLS slot.
- *A pair admitted at the opening ends after the RRLS has opened.* A 183 B
  pair admitted at 106 ms ends at 166.3 ms, after the RRLS's 164 ms opening.
  So the RRLS cannot repeat it in the same turn.

### 5.2 The fixed envelope (period 250 ms)

`mac_policy::plan` with `period_ms` 250 and everything else unchanged
(`rf_air_end_ms` 115, time error 4, write latency 2, margin 1),
`rrls_slot_bytes` 200, `abort_pair_bytes` 248:

| Quantity | Formula | Today (200, 88, 120) | New (250, 200, 248) |
|---|---|---|---|
| RF's next earliest air | period + 14 − 4 | 210 | **260** |
| station window opens | 115 + 4 + 1 − 14 | 106 | **106** |
| RRLS deadline | rf_next − 1 − 4 | 205 | **255** |
| RRLS opens | ⌊(deadline·1000 − span(A))/1000⌋ | ⌊(205000 − 40139)/1000⌋ = 164 | ⌊(255000 − 63862)/1000⌋ = **191** |
| station deadline | rrls_open + 14 − 4 − 1 | 173 | **200** |
| station deadline, no RRLS | rf_next − 1 | 209 | **259** |
| latest open for an owed pair | ⌊(st_deadline·1000 − span(P))/1000⌋ | ⌊(173000 − 46917)/1000⌋ = 126 | ⌊(200000 − 74028)/1000⌋ = **125** |
| one write at the opening, with RRLS | `bytes_within` | 214 B | **297 B** (2 modem packets) |
| same, no RRLS | `bytes_within` | 339 B | **531 B** (3 packets) |
| RRLS slot capacity | `bytes_within` | 92 B | **200 B** |

The guard asserts in `slot_grid.rs:118-123` hold:

- station opening < latest pair open: 106 < 125;
- station deadline < RRLS opening + 14: 200 < 205;
- RRLS deadline + 4 < RF's next air: 259 < 260;
- deadline with no RRLS < RF's next air: 259 < 260.

**Same-turn RRLS repeat.** A real 183 B pair admitted at the opening ends at
106 + 60.3 = 166.3 ms. That is before the RRLS opens at 191 ms, so the RRLS
hears it and repeats it in the same turn (today it cannot, 5.1).

**Window for an immediate Abort.** With the budget it is 106..125 ms (19 ms;
today 20 ms). Admission is by actual size, so a real 183 B pair still goes at
once up to ⌊(200000 − 60261)/1000⌋ = 139 ms (33 ms).

**Other constants:**

| Constant | Today | New | Why |
|---|---|---|---|
| `GRID_PERIOD_MS` / RF profile `turn_period_ms` | 200 | 250 | |
| `RF_WRITE_WINDOW_MS` / RF `RADIO_TURN_BURST_MS` | 60 (RF computes 30 % of period) | **60, absolute** | RF must not grow its burst to 75 ms with the period |
| `RF_AIR_END_MS` | 115 | 115 | burst unchanged |
| `RRLS_SLOT_BYTES` | 88 | 200 | |
| `ABORT_PAIR_BYTES` | 120 | 248 | |
| `JOIN_TURN_EVERY` | 5 (1 s) | **4** (1 s) | keeps "an RRLS that joins is heard within a second" |
| RF `RADIO_TURN_BEACON_LATEST_PCT` | 20 % (40 ms) | **40 ms absolute** | |
| `OFF_GRID_AIR_FROM_MS` | 125 | 125 | RF's air end unchanged |
| `LINK_METRIC_EWMA_TURNS` | 32 (6.4 s) | 26 (6.5 s) | same memory in seconds |
| RF `RF_RADIO_TURN_WAIT_US` (declared link estimate) | 49,000 | recomputed by `window_link_estimate` | |

**Alternatives considered** (all with today's RF burst):

| Option | M (immediate-Abort window) | RF B/s | Station B/s with / without RRLS | Notes |
|---|---|---|---|---|
| 200 ms, budgets 212/164 | −16 (does not fit) | 3455 | – | rejected |
| 200 ms, RF burst cut until it fits | 20 | ≈ 2000 (−42 %) | – | RF air must end by 79 ms; rejected |
| 240 ms, budgets 212/164 | 24 | 2879 | 1179 / – | not a divisor of 1000; tied to the 96 B text rule |
| **250 ms, budgets 248/200** | **19** | **2764** | **1188 / 1890** | **recommended**: robust to the text rule, 4 turns per second |
| 300 ms, budgets 248/200 | 69 | 2303 | 1680 / – | longer waits for everything |

### 5.3 Adaptive turn-taking inside the envelope

The fixed plan above is the **fallback and the bound**. On top of it, nodes
hand the channel over early where that cannot lengthen a safety wait
(msg543).

Revision 2 (review H1) adds that last condition. Revision 1 let a node that
had yielded stay silent until its next phase. A frame queued just after the
yield then waited for the next fixed opening: about 331 ms, against 250 ms,
with the first ABORT copy at 391–405 ms instead of 310 ms, and a mean wait of
about P/2 = 125 ms instead of 94 ms. Revision 2 adds a safety re-entry rule
that keeps every bound in sections 9–11 equal to the fixed plan's.

**Terms**, per node X in a turn:

- `open_X` and `deadline_X`: X's fixed window (5.2).
- `L_X = ⌊deadline_X − span(P_X)⌋`: X's fixed latest safety open, where P_X
  is X's safety budget. For the station, L = 125 (139 for a real 183 B pair,
  by actual size). For the RRLS, L = 191.
- **Safety reservation of X**: [start_X, deadline_X], always kept for X.

**The cycle.**

- RF (node 0, the root) always starts at the grid boundary with its beacon.
- The ground phases follow in node-id order (GS, RRLS, further mesh nodes).
- On LR2021 profiles an **adaptive data region** follows. It does not exist
  on the RFD (see below).

**End of turn and YIELD.**

- A node sets E = 1 on its last frame of the turn.
- A node with nothing due at its phase start sends a link-own YIELD instead:
  `59 01 seq next backlog`, 5 B payload, 9 B on the UART, 3.6 ms of air on the
  RFD (9 + 20 B at 0.125 ms/B). Its fields:
  - `seq`: the turn sequence;
  - `next`: the next owner, per the sender's table;
  - `backlog`: log₂ of the bytes it has due.

**Rule Y1, safety re-entry and reservation keeping.**

- **Reservation keeping** (re-review H1). A non-Safety write that starts
  before `open_X`, that is in an early-start extension, is admitted only if
  it **ends by `L_X`**. The safety budget then still fits by `deadline_X`
  after it.
  - Without this, a station that started at about 24 ms could fill
    24 → 200 ms with data. An ABORT queued at 25 ms would then wait for the
    next opening (about 331 ms; first copy 391–405 ms), and a Launch likewise
    (about 330 ms, against L1's 250 ms).
  - From `open_X` onward, writes are admitted as in the fixed plan. A frame
    queued at t ≥ `open_X` then waits at most until the next turn's opening,
    which is ≤ P.
- After its E or YIELD, X sends no Bulk or Normal frames this turn.
- X **may still send Safety- and Control-class frames** that start by `L_X`
  and end by `deadline_X`, exactly as in the fixed plan. An ABORT or Launch
  queued just after the station yielded therefore still goes at once, up to
  125 ms (139 ms by actual size).
- The root has no re-entry. Its frames queued after its E wait for its next
  burst, at most one period. Today they also wait up to one period after its
  60 ms write window closes.
  - **The knock-on for Launch.** An FC Launch receipt that arrives just after
    RF's early E waits up to 250 ms + span. The Launch round trip then exceeds
    the station's 400 ms retransmit more often, which means more absorbed and
    re-receipted FLIGHT_COMMAND retransmits.
  - **Option for Rylan** (open question 16): RF never sends E before its
    60 ms write window ends. Receipts arriving in 0–60 ms then always go in
    the same burst. The station's early start shrinks to "after RF's air
    ends", which is earlier than 106 ms only when RF's last write was short.

**Rule Y2, early start.** Y, the successor of X, may start before `open_Y`
only when all of these hold:

- (a) Y heard, in this turn (same `seq`), an E or a YIELD from X that
  names Y, and Y's own current table also lists X as Y's predecessor;
- (b) X has no safety reservation still open: X is the root, or the time is
  past `deadline_X`;
- (c) Y still ends by `deadline_Y`.

Condition (b) is what keeps the bound. A ground node's reservation runs to
its deadline, so only **the root's early E** lets a successor start early.

**What adapts on the RFD.**

- **RF's early hand-back** (E on its beacon or last frame) lets the station
  start as soon as it hears it, instead of at 106 ms. This lengthens the
  station's window, for example from about 24 ms → 200 ms instead of
  106 → 200 ms when RF is idle.
- **Ground phases do not move.** The station's reservation runs to its
  deadline, which is where the RRLS's opening already sits.
- **There is no tail on the RFD.** The RRLS's reservation runs to 255 ms,
  which is RF's next air minus its guard.
- **So adaptivity on the RFD gains station uplink only, when RF is idle.** RF
  downlink stays at 2764 B/s in every case. Revision 1's "+9 % with a tail"
  estimate is withdrawn: that tail sat inside the RRLS's reservation.

**What adapts on LR2021 profiles.** A safety reservation costs only the air
of one safety budget plus guards: 2–11 ms on FLRC (LR2021 plan 3.3). So the
cycle is short fixed reservations followed by a data region. Inside the data
region, owners hand over by E or YIELD, and leftover time goes round-robin
to nodes that reported backlog. Safety frames never use the data region:
they wait for their node's next reservation, within one cycle S. The LR2021
plan, section 3.2, has the numbers.

**Rejected option (open question 2).** Free yields on the RFD without Y1/Y2:
roughly +36 % RF downlink when the ground is light, at the cost of the
331 ms worst wait and the 125 ms mean described above.

### 5.4 Lost yields: no deadlock, no double transmission

Invariants for every node X in turn `seq`:

- **I1.** X transmits only in [start_X, deadline_X]. Here start_X is either
  `open_X`, or an early start allowed by Y2.
- **I2.** After its E or YIELD, X sends only Y1 frames (Safety or Control,
  starting by `L_X`, ending by `deadline_X`).
- **I3.** The fixed plan is collision-free (the guard asserts in 5.2).
- **I4.** An early start needs an E or YIELD from the predecessor for this
  turn's `seq` that was positively heard and passed both the parity and CRC
  checks, plus Y2(b).

**Proof sketch.**

- **Consecutive owners X then Y.**
  - If Y starts early, Y2(b) says X is the root or past `deadline_X`. The
    root has stopped (it has no re-entry), and a ground X is past its window
    (I1). So there is no overlap.
  - If Y starts at `open_Y`, I3 applies.
- **Non-consecutive owners** follow by induction.
- **Deadlock.** Every phase has a time-based fixed start, so none can occur.
- **A lost E or YIELD** costs only the early start.
- **A late or duplicated yield** carries an old `seq` and is ignored.
- **Safety bound.**
  - A Safety frame queued at X at time t, before `L_X` in X's window, goes
    at once. At worst it waits until a running write ends, and Y1 makes that
    ≤ `L_X` in an extension.
  - Otherwise it goes in X's next window, whose start is never later than its
    fixed opening.
  - This is exactly the fixed-plan behaviour, so every worst case and mean in
    section 11 is the fixed plan's.

### 5.5 N nodes (meshing)

**The phase table.**

- The root (the lowest-id air node holding the time lock) lists the nodes it
  hears in its beacon (the `table` bitmap).
- A node joins by sending a link-own JOIN in the join phase: every 4th turn
  on the RFD (today's join turn), or a join reservation every K cycles on
  LR2021.
- The root lists a node from the first frame it hears until 10 s after the
  last one (`RRLS_ABSENT_HOLD_MS`, generalised).

**What the table is used for** (review H2, M2). Only for **skipping**: an
early start or a data-region grant that passes over another node's phase.

- **A node's own fixed phase never depends on being listed.**
- The station and the RRLS keep using their fixed phases while they
  free-run on the grid, for up to 30 s without a beacon
  (`GRID_LOCK_HOLD_MS`, `slot_grid.rs:378`).
- After that they drop to heard-gap mode, and after 1 s of silence they
  free-run (`TURN_FREE_RUN_SILENCE_MS`), as today.
- So a downlink fade with a working uplink can never silence the station's
  manual ABORT.

**Skipping node Z** (starting early past Z's phase, or granting Z's time to
someone else) is allowed only when all of these hold:

- the beacon of **this turn** (same `seq`) omits Z;
- the skipper itself has not heard Z for 10 s;
- the YIELD's `next` agrees with the skipper's own table.

The skipper's own view is authoritative. A stale `next = 0` from a node that
missed the table update therefore cannot hand over Z's reservation. A newly
listed node is skipped by nobody, because the skipper must hold this turn's
beacon.

**Members beyond the station and the RRLS** (node ids 3–7, LR2021 only):

- They use their reservation only while the latest beacon they heard lists
  them.
- They stop on the first beacon that omits them, and fall back to the join
  phase.
- With no beacon at all, they stay silent except in the join phase.

**Hidden nodes.** Ground nodes may not hear each other, but everyone hears
the root. The 10 s "not heard by me" condition stops a skipper from passing
over a node it cannot hear but the root lists. A node whose uplink to the
root fades stays listed for 10 s, so nobody skips it.

**Collision avoidance.** TDMA phases only, with no carrier sense. On the RFD,
listen-before-talk does not help: the bench showed 97–99 % loss with both
ends at 20 frames per second (`reports/Radio MAC scheduling options.md`).

**Fairness.**

- Each phase is capped at its fixed length.
- On LR2021, data-region leftovers are granted round-robin by `seq` among
  nodes with backlog > 0.

**Several air nodes** (for example a second RF board).

- Each air node is a phase.
- The root is the lowest air node id with the time lock.
- A ground-only mesh after landing is rooted by the lowest ground id.

**Bounds with N nodes on the RFD.**

- Each extra ground phase that must hold a safety repeat needs about
  span(200) + 9 ms ≈ 72.9 ms. The period becomes 250 + 73·(N_ground − 2) ms.
- **Assumption for the RFD: N ≤ 3** (RF, GS, RRLS) at 250 ms, as today.
- Larger meshes are for the LR2021 boards (LR2021 plan, section 3).

**Routing.** Routing and forwarding stay in SEDSnet (relay sides, discovery
routes, multipath). The driver only gets frames on and off the air.

### 5.6 Coexistence with the new LR2021 boards

The LR2021 cannot talk to an RFD900x over the air:

- The RFD900x2 ASYNC 4.03 firmware is closed. Its frequency-hopping sequence,
  framing, whitening and ECC are undocumented.
- Even a GFSK match on the LR2021's FSK modem would have to reproduce all of
  that. Neither practical nor supportable.

So mixed fleets are **two radio networks bridged by SEDSnet**: a node carrying
both radios has two sides, and SEDSnet routes between them. The details and
the options for Rylan are in the LR2021 plan, section 6.

---

## 6. Application changes (GS, RRLS, RF)

Every stop rule below is today's rule, unchanged. Only the code that runs it
moves.

| Behaviour (station-command-repeats row) | Today (driver) | New (application, through SEDSnet 3.4) |
|---|---|---|
| ABORT copy in every station window until confirmed (sticky, row 6) | `AbortGapCopies` + `ABORT_STICKY_OWED`, `uart_device.rs` | `manual_abort_resend` sends the ABORT with `Repeat::EachWindow{until: Cancel}` + `relay_repeat` and cancels when every owed AV-bay board reads Aborted, on Reset, on a recovery, or on a newer Abort (the existing `set_abort_sticky_owed(false)` sites) |
| Automatic ABORT copies for 4.8 s (row 6, not sticky) | `ABORT_GAP_COPY_WINDOW_MS`, retired when SEDSnet no longer pending; the standby RRLS repeats these too | `Repeat::EachWindow{until: DeadlineMs(4800)}` **+ `relay_repeat`** (kept, review M6), cancelled on `AllOwnersAcked` |
| owed FLIGHT_STATE=15 rides every copy | `ABORT_GAP_FLIGHT_STATE` | the station's own Aborted FLIGHT_STATE write sent as `companion_of` the ABORT handle with the same repeat, cancelled when every AV-bay board reads Aborted |
| +110/+220 ms FLIGHT_STATE copies (row 7) | `AbortStateBurst` | `Repeat::AtOffsets([110, 220, 0, 0])` on the FLIGHT_STATE=15 write; cancelled when RF, FC and PB show the Abort |
| Pilot open drops every copy (rows 6–8) | `drop_abort_repeats` | `abort_after_pilot::watch` cancels every repeat handle and tells the RRLS app (and its link) to cancel |
| RRLS repeat (row 8) | `RrlsAbortRepeat` decodes the heard ABORT | the RRLS link repeats the relay-repeat frame (4.3); the RRLS app cancels on AV-bay-shown and Pilot |
| raw radio injection when unrouted (row 4) | `inject_abort_on_radio` through a radio injector | `SendOptions{force_side: radio}`; same triggers and stops |
| Abort readback queries take critical air | `ABORT_READBACK_ACTIVE` + type check (G17) | `abort_confirm.rs` sends its BOARD_RECOVERY_REQUESTs with `link_class: Control` while active |
| HEARTBEAT liveness lane and 1 s skip (G22) | driver priority 251 + skip | HEARTBEAT declared IMMEDIATE + `latest_value`; the skip is removed so every 500 ms heartbeat goes (section 11.1) |
| GPS thinning on RF (R10) | `radio.c` 1 frame/s per flow, by type | RF application publishes GPS to the radio side at the rate it wants (or declares the type's batch level/`latest_value`); `radio.c` thins nothing |
| RF abort status push on FLIGHT_STATE=15 | `flight_state_cache.c` (application) | unchanged |

`docs/station-command-repeats.md` rows 6–8 change "Place" to the application
files, with the same trigger, interval and stop. The R1/R2 "N" findings for
rows 6–8 stay as they are; whether to bring them into the rules now is open
question 5.

---

## 7. Driver changes (GS, RRLS, RF)

**GS / RRLS (`backend/src/comms`, `telemetry_task/radio_io`, `rrls`).**

- **Delete the content rules:**
  - `is_abort_frame`, `is_abort_flight_state`, `abort_critical_id`,
    `AbortCopies`, `AbortGapCopies`, `AbortStateBurst`, `RrlsAbortRepeat`
    decode, `ABORT_*` statics, `send_abort_pair_tracked`;
  - the backlog's `pop_critical`, `radio_lane_priority`, `urgent_control`,
    `is_protected_type`, `own_retransmit`, `must_not_starve`,
    `station_answered_request`;
  - receipt and command contracts (`closes_radio_packet_batch`,
    `radio_packet_boundary_contract`, `radio_batch_control_contract`,
    `is_radio_batch_command`);
  - the heartbeat skip, `heard_frame_source` by source address, and the
    beacon flight state.
- **The writer becomes:** a pull loop (4.2) + `WindowCursor` placement + the
  yield protocol (5.3) + framing v2 (4.1) + link FEC by hints.
- **`station_answered_request`** (managed-variable requests the station
  answers itself, `radio_io.rs:215-223`) moves to SEDSnet's ingress target
  filter (feature `ingress-target-filter`, already in 11.0). The application
  declares which variables the station serves, so they are never routed to
  the radio.
- **Receipt and command contracts.** These shaped the RF turn to wait for an
  ACK. They are replaced by nothing at the link: SEDSnet orders receipts
  (class 0, IMMEDIATE) ahead of data, and RF's own burst carries them.

**RF (`Core/Src/radio.c`, `telemetry.c`).**

- **The queue becomes a pull client.** The 12-slot, 2056 B queue
  (`radio.c:53-81`) shrinks to a 2-write DMA staging area: one on the wire,
  one staged. Removed:
  - priority, class and flow tables;
  - stale drop, replacement and eviction;
  - control reserve, retry suppression, the 7:1 streak and same-class
    batching;
  - ACK contracts and borrowed ACK;
  - obsolete drop: SEDSnet already decides "satisfied"
    (`seds_router_relayed_frame_satisfied`); with pull, a satisfied frame is
    simply never pulled;
  - GPS thinning and the RX type de-dup.
- **The turn logic** (`radio.c:394-497`, `radio_turn_grid.h`) keeps its grid
  and gains E and YIELD (5.3; no tail on the RFD).
- **FEC** eligibility comes from hints.
- **The time-sync watch** keys on the `timing_sensitive` hint, not on
  priority 254 (`telemetry.c:520-524`).
- **The radio side** registers as a pull side (`seds_router_add_side_pull`).
- **RX passes every CRC-valid frame to the router.** Anti-replay drops the
  copies.

---

## 8. Air and capacity accounting

**Per turn, by hand, RFD:**

- **RF burst:** 691 B (60 ms of UART at 115,200 baud; `radio.c:491-497`).
- **Station:** 297 B with an RRLS heard; 531 B without one, except every 4th
  turn, which is a join turn.
- **RRLS slot:** 200 B (HEALTH 21 B every 250 ms uses about 10 %).
- **Air framing:** 20 B per modem packet. Setup: 4–7 ms per packet.

| Per second | Today (200 ms) | New (250 ms) | New, RF idle and handing back early |
|---|---|---|---|
| RF downlink | 691 × 5 = 3455 B/s | 691 × 4 = 2764 B/s (−20 %) | same |
| Station uplink, RRLS heard | 214 × 5 = 1070 B/s | 297 × 4 = 1188 B/s (+11 %) | more: the window starts at RF's heard end instead of 106 ms (to be measured) |
| Station uplink, no RRLS | (339·4 + 214)/5 × 5 = 1570 B/s | (531·3 + 297)/4 × 4 = 1890 B/s (+20 %) | more (same reason) |
| RRLS reserved | 88–92 × 5 ≈ 450 B/s | 200 × 4 = 800 B/s | same |
| Turn waits (worst, one turn) | 200 ms | 250 ms | 250 ms |

**Link estimate.** The rate SEDSnet's side link estimate declares
(`slot_grid::window_link_estimate`) is recomputed from these figures. It is
the existing (P − W)²/2P + span formula, now with P = 250 and W equal to the
usable window.

---

## 9. Launch-path changes (explicit, before → after)

Launch over the radio means the FC's part of Launch: the station's Launch
FLIGHT_STATE write and the Launch FLIGHT_COMMAND, with their receipts.

- **The VB and AB sequences** go over the umbilical and CAN. Their transport
  is touched only by the SEDSnet 13.0 declaration changes, L11–L12, which are
  declared to reproduce today's behaviour.
- **At the application level**, nothing below changes *what* is sent or
  *when* the application sends it. "Launch FLIGHT_STATE is never resent"
  stays true.
- **At the transport level**, some responses do change, for example RF's
  receipts for duplicates (L4; review M3). Each one is listed.

| # | Change | Before | After |
|---|---|---|---|
| L1 | Radio period | a Launch frame waits ≤ 200 ms for a station window | ≤ 250 ms (+50 ms worst). Safety re-entry (Y1) keeps this bound after the station yields; RF's early hand-back can only open the window earlier |
| L2 | Who orders Launch frames on the radio | GS driver content rules: `radio_lane_priority` → 255 for `RECOVERY_CONTROL_TYPES`, `urgent_control` first in the control lane, `is_radio_batch_command` batching, control-capacity loans (`radio_io.rs:66-200`, `comms.rs:229-340`) | SEDSnet order from declarations: FLIGHT_STATE and FLIGHT_COMMAND scheduling class −1, link class Control, IMMEDIATE; ABORT −2 goes first (keeps "ABORT beats old Launch") |
| L3 | Station window placement | control frames go after an owed Abort until 126 ms, then in window order | the same rule, by class: an owed Safety frame goes first (it is pulled first); Launch frames follow in the same write if they fit (see the note below) |
| L4 | RF RX de-dup of Launch frames | type-list filter on FLIGHT_COMMAND/FLIGHT_STATE: key (type, len, CRC32), 8 entries, 1 s, silently dropped (`telemetry.c:596-619`) | SEDSnet anti-replay by origin epoch and sequence (512 entries); a duplicate is **re-receipted** at most once per R ≤ 200 ms (3.4) and not delivered twice. This changes RF's responses |
| L5 | RF TX of the FC's Launch receipts downlink | RF ACK contracts, borrowed ACK, 7:1 control streak (R6, R8, R9). A receipt that misses RF's 60 ms write window waits ≤ 200 ms | SEDSnet order (receipts class 0, IMMEDIATE) pulled into RF's burst. A receipt that misses the burst, or arrives after RF's early E (RF has no re-entry), waits ≤ 250 ms + span. Knock-on: more Launch round trips over 400 ms, so more absorbed and re-receipted FLIGHT_COMMAND retransmits. Option: no RF E before 60 ms (OQ 16) |
| L6 | RF retry suppression of Launch retransmits | byte compare against queued copies (R7) | SEDSnet does not queue a retransmit whose original has not been pulled (3.4) |
| L7 | Bytes on the wire | `A5 5A len` + RR marker (1 B) + frame | `B5 5x len/flags` + frame (−1 B) |
| L8 | Time sync used by the clock-step fix | RF watches priority-254 frames for the TX-complete stamp | RF watches the `timing_sensitive` hint; same stamp path (`seds_router_note_frame_sent`) |
| L9 | RF's step inhibit by flight state (states 6..16, `timesync_step_policy.h`) | RF application reads FLIGHT_STATE | unchanged (application) |
| L10 | Beacon | carries RF's FLIGHT_STATE | does not; nothing on the Launch path read it |
| L11 | Batch exemption on **every board** (CAN, umbilical, radio) | by name and priority: ABORT, COMMAND, `*_COMMAND`, schema priority ≥ 128 are never batched (`config/shared.rs:73-76`, `batch_tx.rs:119`) | by declaration: each such type is declared IMMEDIATE in the SEDS schema; a type the application lists without its declaration fails the build (3.1). Intended: no behavioural change on VB/AB/FC/PB |
| L12 | FLIGHT_STATE scheduling class | data, ordered by schema priority | −1 (urgent) on GS, RRLS, RF and gateway only; VB, AB, FC and PB unchanged. On those four routers, Launch FLIGHT_STATE goes ahead of network control and data |
| L13 | Urgent band and the priority-burst cap (M4) | `MAX_PRIORITY_BURST` can serve an old low-priority item after 8 high-priority ones, on all seven routers | the urgent band is exempt **only where the router option `urgent_burst_exempt` is on: GS, RRLS, RF, gateway**. VB, AB, FC and PB unchanged (all seven declare urgent classes, so it is gated per router) |

Note to L3: a Launch frame is a reliable command, about 60–90 B (synthetic
estimate). A full station write holds 297 B. A Launch queued with no Abort
owed goes in the next station write with everything due, Launch first by
class.

**Unchanged on the Launch path:**

- what Launch sends;
- the Launch admission and lock;
- the VB's AB-acceptance rule;
- "auto aborts off only after acceptance + ack";
- the 850 psi rule;
- away-drops on the umbilical (`radio_io/away_drops.rs`, not radio);
- the no-repeat rule for the Launch FLIGHT_STATE.

---

## 10. ABORT-timing changes (explicit, before → after)

| # | Change | Before | After |
|---|---|---|---|
| A1 | Wait for the first copy | ≤ 200 ms to the next window | ≤ 250 ms (kept after a yield by Y1, 5.3) |
| A2 | Station safety budget, window | pair 120 B; window 106 → 173 ms; latest open 126 | pair 248 B; window 106 → 200 ms; latest open 125 (139 for a real 183 B pair) |
| A3 | RRLS slot | 88 B, 164 → 205 ms | 200 B, 191 → 255 ms |
| A4 | Overrun | a real pair admitted after 112 ms runs past 173 ms into the RRLS slot; a real RRLS repeat runs 8.5 ms into RF's next burst | impossible: admission by actual size against the deadline; refused and logged if it would not fit |
| A5 | Same-turn RRLS repeat | fails for a real-size pair (its air ends at 166.3 ms, after the RRLS opens at 164) | works for pairs whose air ends before about 185 ms (the RRLS opens at 191, less its receive and hand-off time); for example a real pair admitted at 106 ends at 166.3. A real pair admitted late (at 139 it ends at 199.3) is repeated the next turn, within the RRLS's 1 s hold |
| A6 | Copy cadence | one per 200 ms window (5/s) | one per 250 ms window (4/s), same stop rules, run by the application (section 6) |
| A7 | +110/+220 ms FLIGHT_STATE copies | land in the next one or two 200 ms windows | same offsets; land in the next one or two 250 ms windows (one copy per window) |
| A8 | Heard-gap jitter (grid unlocked) | ABORT re-sends start 0–20 ms into the gap, or 0–40 ms free-running | every retransmitted frame (the `retransmission` hint), not only ABORT |
| A9 | Beacon Aborted flag and flight state | sent every turn, informational on GS | removed |
| A10 | RF de-dup of copies | type filter, 1 s window, before the router | anti-replay in the router; a duplicate is re-receipted at most once per R (≤ 200 ms for the station's frames); long repeats re-originate every 256 station originations or on Exhausted (3.4) |
| A11 | RRLS repeat trigger | RRLS decodes a heard station ABORT (manual or automatic copies) | RRLS repeats any heard station frame with the relay-repeat bit; the station's manual **and** automatic ABORT copies carry it |
| A12 | RRLS repeat stop | no station copy for 1 s, AV bay shows Abort, or Pilot | same three, the first by the link, the other two by the RRLS app |
| A13 | Unrouted Abort injection | raw radio injector | `force_side`; same triggers and stops |
| A14 | Abort readback queries | type check while active | per-send Control class while active |
| A15 | Pair write | `send_abort_pair_tracked` checks types | companion pulled with its leader in one write |
| A16 | First write never out of turn | yes | yes (unchanged) |
| A17 | ABORT protections on **every board** | by name: never force-completed, exhaustion reported, routed to all known sides when unrouted (`forwarded_receipts.rs:355,376`, `reliable_timeouts.rs:292`, `routing_api.rs:298`) | declared properties in the SEDS schema; missing → build failure and a start-up fault that blocks arming (3.1). Intended: identical behaviour |
| A18 | ABORT scheduling class | ABORT and FLIGHT_COMMAND −1 on RF, gateway, VB, AB, PB and FC (tie by queue order) | −2 on GS, RRLS, RF and gateway (ABORT before Launch there); VB, AB, PB and FC unchanged at −1, where ABORT and Launch still tie by queue order |
| A19 | Urgent band and the burst cap | as L13 | as L13 (gated to GS, RRLS, RF, gateway) |
| A20 | VB/AB handling of a re-delivered manual ABORT (needed for re-origination, 3.4) | every manual ABORT delivery re-latches with new intent: bumps the recovery epoch, resets the safety report, re-applies the stop, invalidates tickets (`ValveBoard26 thread_comm.c:842-853, 175-183`; `ActuatorBoard26 thread_comm.c:702-715`) | a delivery with the same original UTC timestamp as the current latch is acknowledged only; a new timestamp behaves as today. **This is an ABORT-path firmware change on VB and AB.** Without it, re-origination stays off |

---

## 11. Timing proof

Model:

- independent packet loss *p* per modem packet;
- the ABORT + FLIGHT_STATE=15 pair is one modem packet and is lost together;
- the RRLS hears the station and RF hears the RRLS each with loss *p*;
- a copy goes in every window (the sticky operator Abort).

All times are from the moment the frame is queued in the station router.

Fades are correlated in reality. The report's flight and harsh scenarios
(1.5–3 s fades) are covered by the simulations in section 12, not by this
arithmetic.

### 11.1 HEARTBEAT vs the FC's 3 s GND_TIMEOUT

- The station sends HEARTBEAT every 500 ms (`GS_HEARTBEAT_INTERVAL_MS`,
  `main_loop.rs:25-29`), declared IMMEDIATE (3.2). The FC
  latches Lost_GroundStation after 3000 ms without one
  (`radio_io/transport.rs:39-46`).
- A heartbeat's latency L lies in [L_min, L_max], with L_max − L_min ≤ one
  period + span ≈ 250 + 30 = 280 ms (HEARTBEAT about 40 B, span(40) = 30.0 ms, appendix C).
- With *m* consecutive losses, the gap between delivered heartbeats is
  ≤ (*m* + 1)·500 + 280 ms.
  - *m* = 4: 2780 ms < 3000.
  - *m* = 5: 3280 ms.
- So **a timeout needs ≥ 5 consecutive losses**. Its probability per
  heartbeat is *p*⁵.
- **Today**, with the skip (≤ 1 heartbeat per 1000 ms on compact links), the
  gap is (*m* + 1)·1000 + 247, so 2 losses can already reach 3247 ms. The
  probability is *p*².

| *p* | 0 | 10 % | 20 % | 30 % | 40 % | 50 % |
|---|---|---|---|---|---|---|
| today (skip on) *p*² | 0 | 0.010 | 0.040 | 0.090 | 0.160 | 0.250 |
| new *p*⁵ | 0 | 1.0e-5 | 3.2e-4 | 2.4e-3 | 0.010 | 0.031 |
| new, expected timeouts per hour (7200 heartbeats × (1−*p*)·*p*⁵) | 0 | 0.07 | 1.8 | 12 | 44 | 112 |

The cost is one HEARTBEAT (about 40 B) per 500 ms instead of per 1000 ms,
about +40 B/s of uplink. The FC's response to Lost_GroundStation is the FC's
own rule. It is not an ABORT trigger in the rules above (a lost client never
aborts), and it is unchanged.

### 11.2 ABORT latency (station press → first air copy → RF → CAN)

**Terms.**

- **Wait W.** Up to the next station phase. With no loss and the window
  already taken by an earlier write, W ≤ 250 ms (today 200 ms).
- **Air end.** W + span(pair).
  - real 183 B: 60.3 ms;
  - bound 205 B: 64.9 ms;
  - budget 248 B: 74.0 ms.
- **RF receive.** The modem's UART output of the ABORT frame: 156·86.8 µs =
  13.5 ms. Then the RF router forwards it to CAN as Safety, IMMEDIATE, with no
  queue ahead of it (`T_can`, measured on the bench; unchanged by this
  design).

**No loss, worst case:**

| | Today (in theory, real 183 B) | New (real 183 B) | New (budget 248 B) |
|---|---|---|---|
| first copy on air | 200 + 60.3 = 260 ms | 250 + 60.3 = 310 ms | 324 ms |
| at RF's MCU | 274 ms + T_can | 324 ms + T_can | 338 ms + T_can |

**Mean wait** (random queue time, ignoring other station traffic): about
(P − u)²/2P, where u is the immediate-admission span.

- Today: u = 112 − 106 = 6 ms → 194²/400 = 94 ms.
- New: u = 139 − 106 = 33 ms → 217²/500 = 94 ms.

The mean is unchanged. This holds because of the safety re-entry rule Y1
(5.3): a station that has yielded still sends an ABORT at once while inside
its window. Without Y1 the mean would be about P/2 = 125 ms, and the worst
wait about 331 ms (review H1).

**Under loss, at 99 %.**

- Copies go every window, so the first delivery needs *n* windows, where
  *n* is the smallest integer with *p*ⁿ ≤ 0.01.
- Direct: latency ≤ W_max + (*n* − 1)·P + span.
- With the RRLS: a turn is missed with probability *p*·(1 − (1 − *p*)²) =
  *p*²(2 − *p*). The repeat's air ends by the RRLS deadline, which is 255 −
  106 = 149 ms after the station opening (today 205 − 106 = 99 ms).

| *p* | *n* direct | today direct | new direct | *n* with RRLS | today with RRLS* | new with RRLS |
|---|---|---|---|---|---|---|
| 0 | 1 | 260 | 310 | 1 | 299 | 399 |
| 10 % | 2 | 460 | 560 | 2 | 499 | 649 |
| 20 % | 3 | 660 | 810 | 2 | 499 | 649 |
| 30 % | 4 | 860 | 1060 | 3 | 699 | 899 |
| 40 % | 6 | 1260 | 1560 | 4 | 899 | 1149 |
| 50 % | 7 | 1460 | 1810 | 5 | 1099 | 1399 |

\*Today's RRLS column assumes a same-turn repeat. For a real-size ABORT
today's RRLS repeats one turn late (5.1, A5), and its 156 B repeat overruns
RF's next burst, so today's real figure is worse than shown and is not
collision-free.

The ABORT reaching RF is also bounded by SEDSnet's own delivery: the reliable
window is 400 ms × 12 = 4.8 s, and the application's copies continue after it
for an operator Abort.

### 11.3 FLIGHT_STATE=15

It is the ABORT's companion in the same write (A15), so its first-copy
latency equals the ABORT's (11.2). The +110/+220 ms copies add chances in the
next windows. With them, the FLIGHT_STATE has at least as many chances as the
ABORT.

### 11.4 Launch

- A Launch frame (about 80 B, synthetic) queued with no Abort owed waits
  W ≤ 250 ms (today 200). It goes in the next station write; span(80) =
  2 + 6.94 + 17 + 12.5 = 38.4 ms. So the first air copy is ≤ 288 ms (today
  238 ms).
- Under loss, SEDSnet retransmits every 400 ms (station tuning), and each
  retransmit takes the next window: 400 ms rounds up to 500 ms at a 250 ms
  period, against exactly 400 ms at 200 ms.
- At 99 % (*n* attempts with *p*ⁿ ≤ 0.01):

| *p* | today | new |
|---|---|---|
| 10 % | 238 + 400 = 638 ms | 288 + 500 = 788 ms |
| 30 % | 238 + 3·400 = 1438 ms | 288 + 3·500 = 1788 ms |
| 50 % | 238 + 6·400 = 2638 ms | 288 + 6·500 = 3288 ms |

  With the station's 4.8 s span the Launch still gets 12 attempts either way.
- Option: set the station's `reliable_retransmit_ms` to 500 (2 periods). The
  attempts then align with windows, and the count over 4.8 s becomes 9 with
  the same coverage. Open question 6.

### 11.5 Routine telemetry capacity

From section 8:

- **RF downlink:** −20 % (no tail on the RFD; 5.3).
- **Station uplink:** +11 % with an RRLS, +20 % without one.

---

## 12. Simulation evidence (before and after)

Collect with the GS fast simulator (`docs/firmware-sim.md`) and fullnet, on
dev before the change and on the branch after it.

**Profiles:**

- bench (1 % iid);
- flight (5 % + 1.5 s fades every 20 s);
- harsh (20 % + 3 s fades every 12 s);
- iid 10 / 30 / 50 %;
- each with and without an RRLS.

**Measures:**

- **Throughput.** Bytes per second delivered per direction (RF → GS, GS → RF,
  RRLS), and offered vs delivered.
- **Latency per SEDSnet class.** p50 and p99 for Safety (ABORT), Control
  (Launch, commands, receipts), Normal (HEARTBEAT, GPS) and Bulk, from queue
  to RF's router delivery.
- **Air use.**
  - idle air time per turn (ms), split into fixed-plan idle and
    yield-recovered;
  - early starts after RF's E, and the station bytes gained by them;
  - yields sent and heard;
  - early starts;
  - fallbacks to the fixed opening.
- **Safety.**
  - ABORT first-copy and delivery latency;
  - copies per Abort;
  - RRLS same-turn repeats;
  - FLIGHT_STATE=15 latency;
  - time to RF, FC and PB "Aborted".
- **Liveness.** HEARTBEAT gaps at the FC (max, and count > 2 s and > 3 s);
  Lost_GroundStation latches.
- **Collisions** in the modem model (must be 0 on the locked grid); refusals
  for size (must be 0 with the shipped schema; any is logged).
- **Anti-replay under long blackouts.** 50 % loss with 60–120 s blackouts,
  plus normal station traffic (2 heartbeats/s, commands), during a sticky
  ABORT repeat. Pass: RF delivers the ABORT after the blackout through
  re-origination, and no copy is lost to a stale drop.
- **Join.** RRLS join and leave time (heard within 1 s; slot freed 10 s after
  leaving).

Use the existing SLOTTRACE / radio link stats (`GET /api/radio/link_stats`),
extended with the yield counters.

---

## 13. Landing plan

One coordinated change across SEDSnet, GS (with the RRLS role) and RFBoard26.
Board `main` takes SEDSnet `main` only after the SEDSnet release (rule:
boards use SEDSnet main).

1. **SEDSnet 13.0.0.**
   - Type properties replacing the names (3.1); urgent-band class order (3.2);
     link hints (3.3); send options, repeats, companions, delivery events
     (3.4); pull API Rust/C/Python (3.5); re-receipt rate limit;
     feature gates.
   - Fail-first tests:
     - (a) an undeclared ABORT-named type gets no special handling;
     - (b) a declared property type does;
     - (c) a pull with `max_bytes` below the head frame returns a smaller
       frame and pins the head for the next window;
     - (d) a repeat goes once per window and stops on cancel, deadline or
       delivery;
     - (e) a companion follows its leader in one batch;
     - (f) a duplicate is re-receipted at most once per R, and R is checked
       against the side's shortest sender retransmit interval;
     - (f2) an `EachWindow` repeat re-originates on Exhausted (and after 256
       originations only if that option is enabled), keeping the original
       header timestamp;
     - (f3) `validate_required_properties` reports a missing property;
     - (f4) an urgent frame is never held by the priority-burst cap;
     - (g) the FC feature set builds with no link code (size check);
     - (h) C and Python parity.
   - Released by tag; check crates.io and PyPI.
2. **GS + RRLS** (one branch).
   - **Fail-first first**, against today's code:
     - (e) on VB and AB, a second delivery of the same manual ABORT (same
       original timestamp) leaves the recovery epoch, the report and the
       tickets unchanged. This **fails today** (A20) and must pass after the
       VB/AB change. A new timestamp must still bump the epoch;
     - (f) a schema that names ABORT without its required properties fails
       code generation (3.1);
     - (a) `abort_pair_fits…` with a 96 B reason must fail against the
       120/88 budgets;
     - (b) a real ABORT admitted at 126 ms must be shown to end past 173 ms;
     - (c) an RRLS repeat of 156 B from 164 ms must be shown to end past
       210 ms;
     - (d) `grep` tests that no file under `comms/`, `radio_io/` or `rrls/`
       mentions `data_type(` or `peek_frame_info` (a new content-agnostic
       guard, like the settings select rule's test).
   - **Then the change:** pull loop, framing v2, plan 250, yields, removal of
     the content rules, application repeats.
   - **All abort sims and fullnet:**
     - `raw_uart_tests/abort_*`;
     - `radio_abort_retirement_tests`, `radio_owner_ack_loss_tests`,
       `radio_refusal_storm_tests`;
     - `rrls/tests/takeover_and_abort`, `heartbeat_owner_relay_regression`;
     - `abort_after_pilot` and `manual_abort_resend` tests;
     - the station-command-repeats checks;
     - the fullnet abort set (mid-stream at 30 %, R30, range, T30,
       clock-sync combo).
   - **Python tests:** `python3 -m unittest discover -s tests`.
3. **RFBoard26.**
   - Pull client; framing v2; beacon v2; E/YIELD (no tail); period 250 with the
     absolute 60 ms burst; removal of R2–R12; GPS rate in the application.
   - RF suites to update and re-run:
     - `test_radio_turn_grid`, `test_radio_turn_cadence`;
     - `test_radio_gps_thinning` (becomes an application test);
     - `test_radio_control_fifo`, `test_radio_receipt_*`,
       `test_radio_obsolete_drop` (these become SEDSnet-order tests);
     - `test_radio_fec`, `test_radio_rejected_span`,
       `test_radio_partial_frame`;
     - `test_abort_relay_receipt`, `test_radio_tx_timing_health`.
   - New fail-first: (a) a frame with an unknown type passes unclassified;
     (b) no symbol from `sedsnet_config.h` type ids is referenced by
     `radio.c`.
4. **Launch gate** (`telemetry_task/tests/launch_gate.rs`, `launch_core.rs`,
   held-launch, launch admission latency, flight command order, the FC
   command launch diagnostic). Expected differences, each justified:
   - admission-to-air latency bounds widen by 50 ms (L1), and RF receipt
     waits by 50 ms (L5);
   - no change at all on VB, AB, FC and PB from L11, L13 and A17
     (declarations reproduce today; the burst exemption is gated off), other
     than A20 on VB and AB; any other difference there blocks landing;
   - FLIGHT_STATE ahead of network control on GS, RRLS, RF and gateway
     (L12);
   - any test asserting radio lane priorities by type (`radio_lane_priority`,
     `urgent_control`) is replaced by a declaration-order test (L2);
   - RF duplicate handling changes from silent drop to rate-limited
     re-receipt (L4);
   - wire byte counts −1 B per station frame (L7).
   - Nothing else may change; any other difference blocks landing.
5. **Docs in the same commits:**
   - `docs/backend/radio-slot-grid.md` (new plan, yields);
   - `docs/station-command-repeats.md` (rows 4, 6–8 places);
   - `docs/abort-confirmation.md`;
   - RFBoard26 `docs/rfd900-air-budget.md`;
   - SEDSnet's design notes and C header docs;
   - `docs/backend-contract.md` if `/api/radio/link_stats` fields change.
6. **Order of landing.**
   - SEDSnet release → GS and RF branches pinned to it → full suites →
     Mac review (all board firmware and app per the review rule) → push GS
     dev and RFBoard26 dev together.
   - Board `main` is fast-forwarded only after dev passes its full suite.
   - Nothing is flashed by this work.

### Risks

- **RF downlink −20 % under full ground load.** If measured utilisation today
  is above 80 % of 3455 B/s, telemetry will queue longer. Mitigation: batch
  levels; the measurement comes first (section 12). The RFD has no tail to
  fall back on (5.3).
- **SEDSnet 13.0 breadth.** Pull API, repeats and events in three bindings.
  Mitigation: feature gates; the FC builds none of it.
- **Anti-replay stale drop on RF** (512 embedded). The window counts all of
  the station's originations (about 2 heartbeats per second plus commands).
  A byte-identical repeat older than the window floor is dropped with no
  delivery and no receipt. Mitigation: re-origination (3.4). Tested with long
  blackouts plus normal traffic (section 12). The residual risk is a repeated
  ABORT delivery. Today that is **not** a no-op on VB and AB: it bumps the
  recovery epoch. A20 is needed first (test 2(e)).
- **Declaration completeness.** A type left out of the IMMEDIATE list would
  start batching on that board (L11). Mitigation: the build check and the
  deployment lint (3.1).
- **Parity, not a CRC, on the header** (4.1).
- **Bench timing of RF's early hand-back on the real RFD900x** (modem RX
  output delay): measured in HITL before relying on early starts. The fallback (fixed
  openings) is always safe.
- **Re-receipt rate limit** changes the ACK traffic that the GS's tests count.

---

## 14. Open questions for Rylan

1. Approve the 250 ms period with budgets 248 B (pair) and 200 B (RRLS), and
   RF's burst pinned at 60 ms absolute? The alternative is 240 ms with
   212/164, tied to the 96 B text rule.
2. Approve the safety-preserving hand-over rules Y1/Y2 (5.3)? On the RFD
   they give only RF's early hand-back. The alternative is free yields on
   the RFD: roughly +36 % RF downlink when the ground is light, but a worst
   ABORT wait of about 331 ms (first copy 391–405 ms) and a mean of 125 ms.
3. Keep the application's 96 B ABORT reason limit (single-frame rule), or
   drop it? The radio plan holds any single-frame ABORT either way; dropping
   it means a longer reason is chunked unless the side frame grows.
4. Approve SEDSnet 13.0.0 as a major release removing the hard-coded ABORT and
   `*_COMMAND` behaviour in favour of declared properties (3.1)?
5. Rows 6–8 of station-command-repeats (ABORT copies every window, FLIGHT_STATE
   +110/+220, RRLS repeat) are kept exactly. Should they be brought under the
   R1/R2 rules now (stop at the per-board ack), or stay as approved safety
   exceptions?
6. Set the station's `reliable_retransmit_ms` to 500 to align retries with
   250 ms windows (11.4)?
7. Remove the radio HEARTBEAT skip (every 500 ms heartbeat on the radio,
   +40 B/s) as in 11.1?
8. Remove FLIGHT_STATE and the Aborted flag from the beacon (A9)?
9. Header protection: parity bit (0 B, chosen) or a header CRC-8 (+1 B per
   frame)?
10. Station direct writes unwrapped (no RR marker); the RR envelope only for
    mesh and relay frames (4.1). OK?
11. Should the RRLS's own application kinds (POSITION, VOICE, SETTINGS,
    HOST_CONTROL, STATION_STATE) become SEDSnet types later, so the RR
    envelope shrinks to mesh control? (Out of scope here.)
12. Mixed RFD900x and LR2021 fleets: which bridge option (LR2021 plan,
    section 6)?
13. Re-origination of long ABORT repeats (3.4).
    - Approve the Exhausted-only trigger, together with the VB/AB firmware
      change A20 (a re-delivered manual ABORT with the same original
      timestamp does not bump the recovery epoch)?
    - Also allow the 256-originations trigger? That would be an exception to
      the no-needless-repeats rule.
    - Or keep re-origination off, and accept a possible stale drop at RF
      after very long blackouts?
14. The loud-failure check for missing declarations: schema code generation
    plus a start-up fault plus the GS lint (3.1). Is that enough, or should
    the start-up check also block the board's SEDSnet traffic?
15. Classes −2/−1 for ABORT/FLIGHT_STATE, and the urgent-band burst
    exemption, only on GS, RRLS, RF and gateway, leaving VB, AB, FC and PB
    unchanged (L12, L13, A18)? Or make the burst exemption an all-board
    change?
16. RF's early hand-back: allow RF to send E before its 60 ms write window
    ends (more station uplink), or not before 60 ms (Launch receipts never
    wait a period because of it; L5)?

---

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

## Appendix D. Review mapping (revision 2)

| Review item | Where it is addressed | Change |
|---|---|---|
| H1 yields broke the fixed-plan bound | 5.3 (Y1, Y2), 5.4 (I2, proof), summary, L1, L5, A1, 11.2, 8, 11.5, OQ 2 | Safety and Control re-entry after a yield; early start only after the predecessor's reservation ends; on the RFD only RF hands back early; no RF tail; the +9 % estimate is withdrawn; free yields are offered as an alternative with their real bound (331 ms worst wait, 125 ms mean) |
| H2 beacon membership could silence the station | 5.5 "What the table is used for" | A node's own fixed phase never depends on being listed; 30 s free-run and the 1 s heard-gap fallback as today; the table is used only for skipping |
| H3 anti-replay stale drop | 3.4 re-origination, A10, section 12, 13 (f2, e), Risks, OQ 13 | `EachWindow` re-originates after 256 originations or on Exhausted; a long-blackout test; the Risks text corrected |
| H4 SEDSnet 13 changes on every board | 3.1 loud failure, 3.2 scope, L11–L13, A17–A19, 13 (f, f3), launch gate, Risks, OQ 14–15 | Declared properties reproduce today's behaviour; missing declarations fail schema code generation, plus a start-up fault and a GS lint; classes −2/−1 only on GS, RRLS, RF and gateway |
| M1 HEARTBEAT max wait | 3.2, 6, 11.1, G22 | HEARTBEAT is IMMEDIATE + latest_value; the source is `main_loop.rs:25-29` |
| M2 early start with a stale `next` or table | 5.3 Y2(a), 5.5 skipping rules | `next` and the starter's own table must agree; skipping needs this turn's beacon and 10 s unheard; extra members stop on the first beacon that omits them |
| M3 re-receipt interval, Launch responses | 3.4, L4, section 9 intro | R under half the shortest sender retransmit interval; L4 is a transport-level change |
| M4 priority burst | 3.5, L13, A19 | The urgent band is exempt |
| M5 pair accounting | 5.1 table | 192 + 4 + 45 + 4 = 245 B; if the frame is larger, a 252 B budget changes nothing else |
| M6 automatic ABORT RRLS repeat | 6, A11 | Kept: automatic copies also carry `relay_repeat` |
| LOW YIELD size | summary, 5.3 | 5 B payload, 9 B on the UART, 3.6 ms of air |
| LOW AtOffsets in no_std | 3.4, 6 | A fixed `[u16; 4]` |
| LOW repeat RAM | 3.7 | About 850 B including the retained frames |
| LOW "absorbed as complete" | 3.4 | Counts as the window's write, not as reliable delivery |

### Revision 3 (re-review)

| Re-review item | Where it is addressed | Change |
|---|---|---|
| H1 an early-start extension could fill the reservation | 5.3 Y1 (reservation keeping), 5.4 safety bound, L5, OQ 16 | A non-Safety write starting before `open_X` must end by `L_X`; the knock-on for Launch receipts is noted, with the option of no RF E before 60 ms |
| H3 a re-delivered ABORT bumps the epoch on VB/AB | 3.4, A20, test 2(e), Risks, OQ 13 | Exhausted-only trigger, keeping the original header timestamp; the VB/AB change A20 is required, otherwise re-origination stays off; the 256 trigger is listed as an exception to the no-needless-repeats rule |
| H4 board class facts, burst exemption on all boards | 3.2, L13, A18, A19, launch gate, OQ 15 | A18's "before" column corrected (−1 on all boards); "ABORT beats old Launch" stated for GS/RRLS/RF/gateway only; the burst exemption is gated per router |
| LOW A5 late pairs | A5 | Same-turn repeat only for pairs ending before about 185 ms; later pairs are repeated the next turn |
