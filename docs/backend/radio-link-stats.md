# Radio link statistics

GroundStation and RRLS collect link statistics for their AV-bay radio (an
RFD900x2 running RFD ASYNC 4.03) so the team can tell **damaged** packets from
**lost** ones and judge link quality. Code: `backend/src/comms/radio_link_stats.rs`
(counters, derived metrics, gate, recording, API) and
`backend/src/comms/rfd_modem/link_stats.rs` (the command-mode read). Tests:
`radio_link_stats_tests.rs` and `rfd_modem/link_stats_tests.rs`, against the
simulated modem of the modem check; no serial port is opened.

## What the RFD900x can report

Sources: RFDesign *RFD900x Asynchronous User Manual* V1.1 (2018, [M]),
the asynchronous release notes 2.43-2.69 ([RN]), ArduPilot SiK source
(`Firmware/radio/tdm.c`, `mavlink.c`, `packet.c`, master) and the ArduPilot SiK
"advanced configuration" page. Full links in
`FirmwareSimulator/docs/rfd-async-mesh-model.md`.

| Mechanism | On ASYNC 4.03 | Interrupts data? | Used |
|---|---|---|---|
| `ATI7` "Displays RSSI signal report" ([M] Table 3-1) | listed; output format unpublished | yes: needs command mode (`+++`, about 3 s with guard times) | **yes, on request or opt-in idle poll** |
| `AT&T=RSSI` periodic debug report ([M] Table 3-1) | listed | the report is printed into the serial data stream, between received packets (SiK `display_test_output`), so it would interleave with SEDSnet frames; enabling it also needs command mode | no |
| RT (remote) AT commands | "not currently supported in the asynchronous firmware" ([M] pp. 4-5) | | impossible: each station reads only its own modem |
| MAVLink RADIO_STATUS injection (S13 `MAVLINK`, note 1: "Injects RSSI packet when MAVLink protocol used and heartbeat packet detected") | documented | needs MAVLink framing on and the host sending MAVLink HEARTBEATs over the air. With framing on, SiK holds bytes that look like a MAVLink start (0xFE/0xFD, common in SEDSnet payloads) until the claimed frame length arrives or a timeout passes (`packet.c`), delaying or splitting SEDSnet frames, Abort included. The report itself is injected into the serial stream | **no** |
| RFD "SAS" encapsulation (S7/S8 `TX/RX_ENCAP_METHOD` = 2; [RN] 2.47 "Added RSSI to sas link message") | registers present, format unpublished | changes the bytes on every node's UART; link-wide (must match on all nodes) | no |
| ECC / Golay "fixed" packets | **ASYNC has no ECC register** ([M] Table 3-2) | | `corrected_*` stay zero or absent |

SiK's `ATI7` prints (`tdm_show_rssi`):

    L/R RSSI: 182/176  L/R noise: 41/39 pkts: 37  txe=0 rxe=4 stx=0 srx=0 ecc=0/0 temp=38 dco=0

`L/R` are local and remote (the peer's, point-to-point only), `pkts` packets
received since the previous report (SiK clears it each time it prints),
`txe`/`rxe` transmit and receive errors, `stx`/`srx` serial overflows,
`ecc=a/b` corrected bit errors / corrected packets, `crce` decryption CRC
errors on AES builds. RSSI scales about 1.9 per dB: dBm ≈ RSSI / 1.9 − 127
(ArduPilot SiK docs). Whether ASYNC 4.03 prints the same line is unknown; the
parser reads that format, keeps any other `key=value` number, and keeps the
raw answer. Check the first real read's raw answer before trusting numbers.
On a broadcast mesh `remote_*` has no single peer and should be ignored.

## What is collected

**Host counters (always, never touch the modem).** Every 10 s:

* raw-UART frames taken (CRC good) and rejected by their CRC32 (`link_quality`);
* the SEDSnet radio side `rocket_comms`: packets received, sent, and reliable
  retransmissions (`export_runtime_stats`).

Kept for one hour in memory; each 10 s interval is recorded as a
`GS_RADIO_LINK_HOST` row (sender `GS` or `RRLS`), with `modem_hold: true` when
a modem read or check held the radio during it.

**Modem counters (`ATI7`), only on request.** Each read: `+++` after 1.1 s of
host silence, `AT`, `ATI` (identity), `ATI7`, `ATO`. The radio is held about
3 s (bounded at 5 s; a silent modem gives up after one `+++` attempt and an `AT` probe). Nothing is written to the modem. Each read is recorded as
a `GS_RADIO_MODEM_STATS` row with the parsed counters, the raw answer, the
derived values below, how long the radio was held and how data mode resumed.

Recordings hold both row types, so replay bundles carry them (in the CSV and
replay export) with no extra entry.

## When a modem read may run

Only when all hold:

* the station's flight state is **Startup or Idle** (stricter than the modem
  check: not PreFill, FillTest or Aborted);
* no Abort request is pending or latched, no operator Abort is being
  processed, no launch sequence or GSE sequence runs
  (`rfd_modem::station_block_reason`);
* the radio does not carry the RRLS relay or takeover (either role). This is
  checked when the read starts: the read's own pause can make the primary ask
  for the relay after 3 s, which does not cancel it;
* no other modem check, reset or read holds the radio;
* the AV-bay link is a raw-UART serial radio and not a simulated link.

Triggers:

* **Operator**: Connectivity → Radio link statistics → *Read modem
  statistics*, or `POST /api/radio/link_stats/read` (signed in,
  `RadioModemCheck` command permission). 202 `{"accepted":true}` or 409
  `{"accepted":false,"reason":…}`.
* **Idle poll, opt-in**: `GS_RADIO_LINK_STATS_POLL_S=<seconds>` (unset or 0:
  off; at least 60). The first poll waits one period after start. Each poll
  costs a 3 s radio pause, so keep it at several minutes if used.

**Abort.** Every request of the station's retained Abort intent (operator,
abort button, forwarded from the RRLS) and every automatic Abort bumps an
atomic before the Abort is published
(`manual_abort_intent::request_with_wire`, `gse::automatic_abort::send_claimed`).
The read polls it, and the station gate, at every wait (at most 20 ms apart):

* before `+++` was sent: it stops with nothing sent to the modem;
* after: it sends CR and `ATO` at once (150 ms wait for an `ERROR`), then
  closes the port; the radio worker reopens it on its next pass. If `+++` was
  not yet accepted, the CR breaks it and the modem never enters command mode.
  Only if `ATO` is refused twice does it fall back to `ATZ` (4 s).

So an Abort during a read reaches the radio about 0.2-0.4 s later than it
otherwise would (tested: under 400 ms from the request to the port being
free), plus the radio's normal Abort retry if the first copy was dropped
while the port was closed. Outside Startup and Idle no read can start.

The rocket's modem is never read: RT commands are unsupported, and putting the
RF board's modem in command mode would hold the rocket radio. See "Follow-ups".

## Damaged vs lost

`GET /api/radio/link_stats` serves for each read, against the previous read
with the same modem identity:

| Field | Meaning |
|---|---|
| `modem_interval.packets` | packets the modem received intact (its `pkts`) |
| `modem_interval.rx_errors` | packets the modem received damaged and **dropped** (`rxe`). The station never sees them, so they look lost from the host |
| `modem_interval.corrected_packets` | ECC-repaired packets; zero/absent on ASYNC (no ECC) |
| `modem_interval.damaged_percent` | rxe / (pkts + rxe) |
| `modem_interval.counters_reset` | a cumulative counter went backwards: the modem rebooted (e.g. a modem check's ATZ); deltas count from the reboot |
| `host_interval.good_frames`, `crc_failures` | frames the station took and those that **reached it damaged** (cut short or interleaved, failing CRC32) |
| `host_interval.radio_tx_retries`, `retry_percent` | reliable retransmissions: a send or its ACK was **lost** (either direction) |
| `damaged_vs_lost.damaged_percent` | (rxe + host CRC failures) / (pkts + rxe + good + CRC failures) |
| `signal.margin` | RSSI − noise (radio units); `margin_db_sik_scale` divides by 1.9 |

Reading them:

* **Damaged on the air**: `rx_errors` rising. With no ECC on ASYNC nothing is
  repaired, so the only remedies are signal margin (antennas, power, range) or
  fewer collisions (less simultaneous transmitting).
* **Damaged in delivery**: host `crc_failures`. ASYNC streams a packet to the
  UART while it is still on air, so a collision truncates it; RRLS also sees
  interleaved fragments from two senders.
* **Lost**: retries (and gaps in periodic telemetry) with little `rx_errors`
  and few CRC failures: packets never arrived at all (collision not even
  detected as a packet, out of range, modem buffer overflow `srx`/`stx`).
* An ECC question ("would ECC help?") is answered by `rx_errors` vs retries:
  ECC could only repair packets the modem received damaged; it cannot recover
  packets that never arrived. ASYNC offers no ECC setting anyway.

`host_last_5_min` sums the last 30 host intervals for a quick look; the
recording has every interval for later analysis (`export_telemetry_csv.py`,
filter `data_type` `GS_RADIO_LINK_HOST` / `GS_RADIO_MODEM_STATS`).

## API

`GET /api/radio/link_stats` (view_data; also pushed over `/ws` every second):
`available`, `read_allowed`, `blocked_reason`, `running`, `poll_period_s`,
`host_period_ms`, `last_read`, `reads` (newest first, up to 20),
`host_recent` (newest first, 30 intervals), `host_last_5_min`. A read holds
`unix_ms`, `trigger` (`operator`/`idle_poll`), `outcome` (`read`, `unparsed`,
`no_response`, `cancelled`, `failed`), `summary`, `identity`, `counters`,
`signal`, `modem_interval`, `host_interval`, `damaged_vs_lost`, `raw`,
`radio_hold_ms`, `data_mode` (`resumed`, `rebooted`, `untouched`, `unknown`).
`mesh` is the MAC's view ([radio slot grid](radio-slot-grid.md) "Link metric"):
`slots_enabled`, `grid_locked`, `phy`, `link_version` (`v1`, or `v2` with
the link version 2 profile), `turn_period_ms`, the plan
(`station_open_ms`, `station_deadline_ms`, `station_alone_deadline_ms`,
`rrls_open_ms`, `rrls_deadline_ms`), its budgets (`abort_pair_budget_bytes`,
`rrls_slot_bytes`), `size_refusals` (writes dropped because no window of the
link can carry them, each counted once; version 2 only, always 0 on version 1), `rrls_absent`, `rrls_heard_age_ms`,
`rf_beacon_delivery` (share of RF's per-turn beacons heard, 0-1),
`rf_link_etx`, `airtime_cost_100b_us` and `off_grid_frames` (null where not
yet known).
Contract fixture: `backend/tests/contract-fixtures/radio/link-stats.json`.

## Follow-ups

* **Rocket side.** The RF board already counts raw-UART frames taken and
  CRC-rejected (`radio_uart_stats_snapshot`), but every BOARD_HEALTH word is in
  use on RF, so reporting them needs a schema change. An `ATI7` read could
  ride on the RF board's existing boot-time modem check (the radio is already
  in command mode there, before RF joins the network), for one pad-time
  snapshot; same reporting limit.
* **SEDSnet path estimates.** The station declares the radio side's link
  estimate from the slot-grid window plan and RF's beacon ETX
  (`mesh.link_estimate_bytes_per_s`, `mesh.link_estimate_latency_us`;
  [radio-slot-grid.md](radio-slot-grid.md#link-metric-and-link-statistics)).
  Feeding RSSI or the modem's loss counters into path selection would not
  change a decision with one radio side (direct and RRLS relay share it).
* **Packet FEC.** `mesh.fec` reports the radio side's FEC: `enabled`,
  `active_repairs` (0: adaptive off apart from probes), `loss_permille` of
  RF's frames (null until measured), `protected_frames`, `repairs_emitted`
  (by the encoder), `repairs_written` / `repair_bytes_written`,
  `repairs_skipped` / `repair_bytes_skipped` (did not fit the window, dropped),
  and RF's repairs received, frames rebuilt and unrecoverable blocks
  ([radio-slot-grid.md](radio-slot-grid.md#fec-in-the-window-budget)).
* Confirm the ASYNC 4.03 `ATI7` format on the bench (read once, check `raw`).
