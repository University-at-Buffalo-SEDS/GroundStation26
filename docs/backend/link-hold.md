# Planned link outage hold

Code: `backend/src/link_hold.rs` (tests `link_hold_tests.rs`, and
`firmware_update/picofi_tests.rs`). Board side: `docs/link-outage-hold.md` in
ValveBoard26 and ActuatorBoard26.

Rylan (December 2026): "add a mode so the boards downstream know about the
connection drop and put a temporary hold on the connection abort until it
reconnects or 20 minutes go by then it should rearm connection abort".

## Why

A Pico-Fi Install restarts the bridge (estimated 20 to 60 s), and with it the
link to every board behind the gateway. The Valve and Actuator Boards have a
link-loss abort; the other boards only flag the loss (FC) or turn a test output
off (DAQ DAC lease). With today's board rules a board at rest in Startup or
Idle does not trip on a link loss, so at rest the hold changes no output. What
it adds is that each board confirms, by its own state, that it is at rest
before the station restarts the bridge, and a defined end: the station's
OTA gate cannot see, for example, a manual fill at Idle, but the boards refuse
the hold then.

## Messages

No schema change: the existing one-byte board command and valve report.

- Request: `VALVE_COMMAND` / `ACTUATOR_COMMAND` byte `18` holds, `19` cancels.
  Reliable and ordered like every board command; sent once per board.
- Answer and every end: `UMBILICAL_STATUS` `[18, code]` from the board, once.

| Code | `state` | Meaning |
| --- | --- | --- |
| 0 | `none` | No hold (cancelled) |
| 1 | `held` | Held |
| 2 | `ended` | The station link returned |
| 3 | `ended` | The 20 minute limit passed |
| 4 | `ended` | The board left rest |
| 16 | `refused` | Not in Startup or Idle |
| 17 | `refused` | Abort latched |
| 18 | `refused` | A valve or output is not in its rest position |
| 19 | `refused` | A Launch, sequence, test, overpressure window or recovery is under way |

These reports are taken out of the valve report stream at ingress (they are no
valve state and no parse error).

## Pico-Fi Install

After STATUS (something staged), the OTA gate and the cancel check, the station
sends the request to every connected Valve and Actuator Board (seen within the
last 12 s) and waits up to 5 s for every answer. It sends INSTALL only when
every one holds; then it checks the OTA gate and every hold once more right
before INSTALL. A refusal, a missing answer or a hold that ended refuses the
Install (409) with the board's reason, and the station cancels the holds it
got. With no connected board nothing is sent. If the Pico refuses INSTALL the
holds are cancelled; if the INSTALL reply is lost (the Pico may already be
restarting) they stay, and each board ends its own when the link returns.

## What the hold does on a board

While held, the board's link-loss abort does not run. ABORT acts at once; the
Valve Board's continuity abort, overpressure and thermal protections are never
held. Any change away from rest ends it. It ends when the link returns (the
link-loss timers count from the new heartbeat), 20 minutes after it started
(normal rules at once), on any reset (never stored), or on cancel.

## Status

`GET /api/firmware/targets`, the `PICOFI` entry: `picofi.link_hold`, one entry
per board report: `{board, state, code, reason, reported_at_ms, expires_at_ms,
active}`. `expires_at_ms` is the latest time the board's own limit ends it
(first `held` report + 20 min; the board counts from its last heartbeat before
the request, so it ends at or before that). The Install job's `notes` list each
board's hold (`link hold: VB holds its link-loss abort for at most N s more`).

## Not covered (yet)

A GatewayBoard OTA restarts the board between the station and the Valve and
Actuator Boards, the same kind of planned outage; it could ask for the same
hold. Not built.
