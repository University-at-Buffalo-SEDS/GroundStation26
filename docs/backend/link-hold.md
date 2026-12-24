# Planned link outage hold

Code: `backend/src/link_hold.rs` (tests `link_hold_tests.rs`, and
`firmware_update/picofi_tests.rs`). Board side: `docs/link-outage-hold.md` in
ValveBoard26 and ActuatorBoard26.

Rylan (December 2026): "add a mode so the boards downstream know about the
connection drop and put a temporary hold on the connection abort until it
reconnects or 20 minutes go by then it should rearm connection abort".

## What it is

A Pico-Fi Install restarts the bridge (estimated 20 to 60 s), and with it the
link to every board behind the gateway. The Valve and Actuator Boards have a
link-loss abort; the other boards only flag the loss (FC) or turn a test output
off (DAQ DAC lease).

With today's board rules a board at rest in Startup or Idle does not trip on a
link loss, and a board accepts the hold only at rest. So the hold changes no
board rule and no output: it is each board's own "I am at rest" confirmation,
which the station requires from every board before it restarts the bridge,
plus a defined end and its reports. The station's OTA gate cannot see, for
example, a manual fill at Idle or a command still queued on the board; the
board refuses the hold then.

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
| 19 | `refused` | A Launch, sequence, test, overpressure window or recovery is under way, or a command is still queued on the board |

These reports are taken out of the valve report stream at ingress (they are no
valve state and no parse error). A HOLD must pass the board's usual command
stamp check and be newer than the last CANCEL; a stale one gets no answer.

## Pico-Fi Install

After STATUS (something staged), the OTA gate and the cancel check, the station
asks every Valve and Actuator Board that is in its topology or was heard this
session (a topology route expires 30 s after the board's last announcement, and
a restarted station starts with an empty topology, so the topology alone can
miss a board). One of them not heard within the last 12 s refuses the Install
before anything is sent ("the Valve Board is in the station's topology but not
heard for N s", or "was heard this session but not heard for N s"). One heard
recently that the topology has no route to also refuses ("... was heard this
session but the station's topology has no route to it"), and so does a station
without the hardware command router; the RRLS holds nothing.

A board heard this session keeps counting until it is heard again or the
station restarts: an unplugged board blocks Pico-Fi Install until then, and
the refusal says so ("a board heard this session counts until it is heard
again or the station restarts"). It never expires by itself, on purpose: a
board the station no longer hears may still hear the station (only its uplink
lost), and Install must not go ahead while such a board might be listening.
Plug it back in (it is heard again) or restart the station once it is really
gone.

It waits up to 5 s for every answer. It sends INSTALL only when every one
holds; right before INSTALL it reads every hold twice, 200 ms apart (so an end
already on its way gets in), then checks the OTA gate once more. A refusal, a
missing answer or a hold that ended refuses the Install (409) with the board's
reason. The station then cancels the boards that hold or did not answer, never
the one that refused (its reason stays in `link_hold`, and it gets no second
packet). With no board in the topology and none heard this session nothing is
sent.

A station link gap of 1.5 s or more between the answer and INSTALL ends the
boards' holds (code 2), so the Install is refused: a flaky link fails safe. If the Pico refuses INSTALL the
holds are cancelled; if the INSTALL reply is lost (the Pico may already be
restarting) they stay, and each board ends its own when the link returns.
When INSTALL provably never went out (no bridge session when it was due; the
session changed before the socket worker took it; or it timed out with the
frame still unclaimed in the update queue, the withdrawn case), the holds are
cancelled too and the job says "INSTALL was not sent: Install did
not happen and the Pico-Fi keeps running its firmware". Only when it may have
gone out (the worker took it) does the job say the Pico may be restarting.

### Flash pauses during a Pico-Fi update (accepted)

Rylan, 2026-12-24: station-sent Pico-Fi updates are accepted with the RP2040's
flash pauses. While the Pico erases flash for the upload it stops serving the
bridge for up to 400 ms at a time, and END adds about 0.15 s for the signature
check. Upload and Install are sent only in Startup or Idle (the OTA gate,
checked again before every chunk), and Install only with every board's link
hold, so a pause never meets a Launch or a board that trips on the link. A
command sent during a pause, ABORT included, waits for it (up to about
0.4 s) and is not lost: bridge frames stay queued on the TCP link.

That holds only with a margin. The station's socket worker drops the session
when one frame's write stays blocked for more than 500 ms (`STALL`,
`backend/src/picofi_tcp.rs`), and a new session empties the bridge queue, so
queued frames, ABORT included, would be lost. A 400 ms pause is 100 ms under
that limit, and the frames written during it normally fit in the kernel's send
buffer, so no write stays blocked that long. `STALL` and the Pico's erase size
must keep that margin: `picofi_tcp.rs` has a compile-time check that `STALL`
is above `PICO_MAX_FLASH_PAUSE` (400 ms); a Pico change that pauses longer
must raise both.

## On a board

Nothing changes while held: the board is at rest, where its link-loss abort
does not trip, and no abort code has a hold gate. ABORT, the Valve Board's
continuity abort, overpressure and thermal protections work as before. Any
change away from rest ends the hold (code 4). It ends when the link returns,
20 minutes after the last heartbeat before the request, on any reset (never
stored), or on cancel.

The boards' millisecond clock is the 32-bit ThreadX tick (wraps after 49.7
days of uptime). A hold across the wrap no longer ends by time or link return,
only by leaving rest, cancel or reset; since the board is at rest, no output
changes.

## Status

`GET /api/firmware/targets`, the `PICOFI` entry: `picofi.link_hold`, one entry
per board report: `{board, state, code, reason, reported_at_ms, expires_at_ms,
active}`. `expires_at_ms` is the latest time the board's own limit ends it
(first `held` report + 20 min; the board counts from its last heartbeat before
the request, so it ends at or before that). The Install job's `notes` list each
board's hold (`link hold: VB confirms rest for at most N s more`).

## Not covered (yet)

A GatewayBoard OTA restarts the board between the station and the Valve and
Actuator Boards, the same kind of planned outage; it could ask for the same
hold. Not built.
