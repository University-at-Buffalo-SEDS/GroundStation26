# Station command repeats (to-do 358)

This is every place where the station program itself sends a board command
more than once. A single send that relies on SEDSnet's reliable delivery is
not counted. The list was made by reading dev 4ec7cfc1, on 2026-12-24. Each
place is checked against Rylan's repeat rules (msg219):

- **R1**: SEDSnet's own reliable delivery goes first. The program resends only
  if that gave up or the board was away.
- **R2**: the repeating stops at once when the board acknowledges, per board
  and per command.
- **R3**: one copy at a time, with a pause. Nothing is sent to a board that is
  absent; the command goes out when it returns.
- **R4**: the board's own reports are used, with no extra polling.
- **No ABORT repeats after Pilot is due.**

Terms used in the table:

- **owed**: an AV-bay board (RF, FC or PB) that is present, in scope and not
  yet reading Aborted.
- **span**: SEDSnet's own retry window, 400 ms × 12 = 4.8 s.
- **readback**: a board's answer to a BOARD_RECOVERY_REQUEST query.

Y means the place follows the rule, P that it follows it only partly, N that
it does not.

| # | Place (backend/src) | Sends | Trigger | Interval | Stop | R1 | R2 | R3 | R4 | After Launch |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | `manual_abort_resend.rs` `step_abort`, the path after SEDSnet gave up | The operator's ABORT, with a new packet id, to every ABORT owner | The last ABORT ran out of retries while an owed board was still on it | Only when no ABORT is pending, and at least 400 ms after the last send | Every AV-bay board reads Aborted, the station leaves Aborted, a recovery starts, or a newer Abort | P: "ran out" is guessed from retries + 3 | P: stops on readback, not on the board's acknowledgement; each copy goes to all owners, the Valve Board and the Actuator Board too | Y | P: the readback comes from the queries in row 13 | Stops at PILOT; a manual ABORT, also one pressed before PILOT and not delivered by then, still reaches each board that never got it, once (row 23) |
| 2 | same file, `send_to_unaddressed` | ABORT, then the Aborted FLIGHT_STATE | An AV-bay board had no route when the Abort went out and has one now | At least 1 s | Once per board | Y | Y | Y | Y | Stops at PILOT; a manual ABORT, also one pressed before PILOT and not delivered by then, still reaches each board that never got it, once (row 23) |
| 3 | same file, `send_when_routed` | ABORT | No pending ABORT named an AV-bay board within 500 ms of the send | At least 1 s, every check until it is shown routed | Shown routed toward the AV bay | P | N: ends when the ABORT is shown routed, not when a board answers | P | N: asks for the topology every 2 s | Stops at PILOT; a manual ABORT, also one pressed before PILOT and not delivered by then, still reaches each board that never got it, once (row 23) |
| 4 | same file, `inject_abort_on_radio` | A raw ABORT and the Aborted FLIGHT_STATE, written straight to the radio | An owed or unheard AV-bay board has no route | Every 1 s | The board is routed, or the stops of row 1 | N: bypasses SEDSnet from the first pass | N | N: also for absent boards | N: asks for the topology every 1 s | Stops at PILOT; a manual ABORT, also one pressed before PILOT and not delivered by then, still reaches each board that never got it, once (row 23) |
| 5 | same file, `network_variables::resend_aborted_flight_state` | The station's Aborted FLIGHT_STATE | It ran out of retries, the Abort was unrouted, or an owed board still does not read Aborted 6.8 s after the last send | At least 6.8 s; none while any FLIGHT_STATE is pending | As in row 1 | P | P: stops per board on readback, but each copy is broadcast | P | P | Stops at PILOT; a manual ABORT, also one pressed before PILOT and not delivered by then, still reaches each board that never got it, once (row 23) |
| 6 | `comms/air_turn.rs` `AbortGapCopies` (sent in `comms/uart_device.rs`) | A copy of every ABORT frame on the radio, with the owed Aborted FLIGHT_STATE | The first radio write of any ABORT | One per radio gap (at least 150 ms apart) or one per 200 ms slot | When not sticky: SEDSnet is no longer pending, or after 4.8 s. When sticky (an operator ABORT not yet confirmed): no limit, and acknowledgements are ignored | N | N | P: paced, but also for an unheard AV bay | P | Stops at PILOT (see row 23) |
| 7 | `comms/air_turn.rs` `AbortStateBurst` | 2 extra copies of an Aborted FLIGHT_STATE write | Each new Aborted FLIGHT_STATE | +110 ms and +220 ms | RF, FC and PB all show the Abort | N | P: all three together | P | Y | Stops at PILOT (see row 23) |
| 8 | `comms/air_turn.rs` `RrlsAbortRepeat` | A standby RRLS repeats the station's ABORT | The RRLS heard the station's ABORT copies | Once per radio turn | The AV bay shows Aborted, or no station copy for 1 s | N | N | P | Y | Stops at PILOT (see row 23) |
| 9 | `network_variables/flight_state.rs` `resend_dropped_flight_state` | The latest FLIGHT_STATE, never Launch | It was dropped behind a FLIGHT_STATE that ran out of retries | Once per such event | One copy | Y | n/a | P | Y | Stops at PILOT (see row 23) |
| 10 | same file, `resend_settled_flight_state` | One more copy of the latest FLIGHT_STATE, never Launch | FLIGHT_STATE writes have been quiet for 3 s | Once per burst | One copy | N: sent even when every owner acknowledged | N | P | n/a | Stops at PILOT (see row 23) |
| 11 | `operator_command_resend.rs` `service` | An operator FLIGHT_COMMAND (not Deploy or Expand) | It was dropped unsent behind a FLIGHT_COMMAND that ran out of retries | At most once per press, within its 4.8 s span | One copy; refused after Abort or a newer command | Y | Y | Y | Y | Yes |
| 12 | `actuator_plumbing/set_resend.rs` | AB fill-drive settings (SET), with check queries | No confirming readback in 6 s | 1, 2, 4 s; at most 4 sends | The readback confirms | Y | Y | Y | P: adds a check query | No (Startup/Idle only) |
| 13 | `board_recovery/abort_confirm.rs` `poll`, `poll_av_bay` | BOARD_RECOVERY_REQUEST readback queries | An operator Abort | Umbilical: 250 ms after a reply that is not Aborted, 3 s if lost. AV bay: first at 600 ms, then 1 s or 2 s | Per board: Aborted read back, or the board's own report | N: the 2 s re-ask is shorter than the span | Y | P | N: extra polling | Yes |
| 14 | `board_recovery/readonly_queries.rs` | Background BOARD_RECOVERY_REQUEST | Always | Every 2 s per board, in turn | None | n/a | n/a | P | N: polling by design | Yes |
| 15 | `board_recovery/coordinator/query.rs` | RECOVER/RESYNC request copies | An operator recovery, board still pending | Every 500 ms, only while no copy is pending | A final board reply, 32 polls, or its time to live | Y | Y | Y | P | Operator action only |
| 16 | `board_config_sync.rs` | DAQ calibration push; AB drive resync (through row 12) | The board's readback differs | Settles for 12 s or 4 s; 3 quick tries, then every 60 s | Readback matches | N | Y | Y | Y | No (Startup/Idle only) |
| 17 | `kg50_input_sync.rs`, `kg1000_input_sync.rs` | DAQ KG50 or KG1000 input variable | The DAQ report shows another input | 2 s × 3, then doubling up to 60 s | The report agrees | N | Y | Y | Y | No (Startup/Idle only) |
| 18 | `launch_site.rs` | LAUNCH_SITE to the FC | The FC's report differs from the configured site | Every 10 s | The FC reports a match, or Launch | N | Y | P | Y | No |
| 19 | `network_variables/network_output.rs` | AV_BAY_UNDERGLOW, FLIGHT_BUZZER | SEDSnet is taken to have given up | 10, 20, 30 s | Readback or acknowledgement | Y | P | P | Y | Possibly (cosmetic) |
| 20 | `daq_dac.rs` | DAQ DAC keepalive; DAC disable | DAC output is on; a disable is requested | Keepalive every 1 s; disable every 250 ms for up to 5 s | The status confirms the disable | N | P | n/a | Y | No |
| 21 | `daq_dac/upload.rs` | DAQ_DAC_TABLE BEGIN/COMMIT and missing chunks | A table upload | 300 to 400 ms, up to 8 rounds | The DAQ status | N | Y | Y | Y | No |
| 22 | `telemetry_task/main_loop.rs`, `heartbeat.rs` | HEARTBEAT to AB, VB and the others | Always | 500 ms; every one goes on the radio too (the radio writer's 1 s skip is gone, radio link design answer 7, so the FC's 3 s GND_TIMEOUT needs 5 consecutive losses) | None | n/a | n/a | n/a | n/a | Yes (a watchdog by design: the boards act after 5 s without it) |
| 23 | `manual_abort_resend.rs` `once_per_board` | The operator's ABORT, once more (PB: the Aborted FLIGHT_STATE instead, also after PILOT); after PILOT the Aborted FLIGHT_STATE once after an ABORT to RF or FC | An operator press: a board that neither acknowledged it nor reads Aborted once no ABORT is pending (retries ran out, never named, or away). Every board after PILOT (also a press made before PILOT not yet delivered, or one a recovery paused); the ground boards in every state | One readback round (3 s) after the board is heard again from away (an operator ABORT its side held and wrote on the return is its copy), else 6.8 s after the last send; only once an ABORT would be addressed to the board (SEDSnet's detailed topology lists it); a send whose own rows never name it (and no acknowledgement or Aborted readback) leaves it owed; another ABORT's traffic does not count; a send whose retries ran out before the board acknowledged goes once more (not PB); PB waits while a FLIGHT_STATE row is pending, and a refused FLIGHT_STATE send is tried at most once a second and given up 30 s after the first refusal (any other outcome or PB away restarts that count) and in any case 120 s after the press's first refusal (never restarted); given up for a board no ABORT is addressed to for 30 s of continuous known presence (not while away, a busy read or on an RRLS; owed again after it returns), or after three sends that went nowhere | Per board: acknowledged (read only from this press's own ABORT rows, their owners read right after the transmit; an acknowledgement between the transmit and that read is missed, leaving at most one duplicate copy) or Aborted read back; at most one further send per board, plus one re-delivery after a run-out | Y | Y | Y | Y | Yes: the only operator ABORT send after PILOT, also for a press made before PILOT and not delivered by then (or paused by a recovery that reset nothing). Automatic ABORTs get no send after PILOT; the station's own "Launch only partly delivered" Abort counts as automatic (Rylan msg472) |

Smaller data transfers also repeat: IGT thrust batches to the FC (every
400 ms until held), SD download block re-requests, and Pico-Fi firmware
replies (up to 3 resends).

These were checked and send once (or re-offer only what SEDSnet refused
while its core was busy):

- `manual_abort_publisher.rs`, `abort_retirement.rs`, `deferred_abort.rs`.
- The AB overpressure abort, sent once (`ab_abort_sent`).
- `gse/tick.rs`, `cold_flow.rs`, `fill_dump.rs`, `turbocharge.rs`,
  `quiet_ground.rs`, `sequences/*`.
- The Launch (`gse/launch_queue.rs`): a CoreBusy re-offer only. The Launch
  FLIGHT_STATE is never resent.
- `retry_pending_daq_log_clock`, `retained_write_retries.rs` (transport level),
  `launch_clock_sync.rs` (station to station, not to boards), the discovery
  refresh, and the DAQ and FC SD operator retries.

## Findings against the rules

- Resolved by gs-abort-after-pilot (to-do 774/358): rows 1 to 10 send no
  ABORT repeat and no Aborted FLIGHT_STATE repeat once PILOT has opened
  (`backend/src/abort_after_pilot.rs`). PILOT counts as open only on evidence
  for this Launch attempt: the VB's PILOT-open report, or the FC in flight
  (never while the station reads Aborted, never when the FC's flight comes
  from a replay). An operator ABORT pressed then, or pressed before and not
  yet delivered when PILOT opened, still reaches every board: SEDSnet's own
  delivery, then at most one further send per board that never got it
  (row 23, tracked by acknowledgement and Aborted readback). The ground
  boards get the same one further send for an operator press in every
  state. Nothing on the Launch path changes. See
  `docs/abort-confirmation.md`.
- Row 1 sends its copies to every ABORT owner, including the Valve and
  Actuator Boards.
- Rows 4 and 6 (sticky) send for absent boards and ignore acknowledgements.
  Rows 3, 13 and 14 poll.
- The traffic numbers before and after (R5) are still missing.

This branch (gs-safety-lostboard) adds no repeat and changes none of these.
The Test Fire lost-board watch sends at most one ABORT per automatic abort,
through the same path as Normal.
