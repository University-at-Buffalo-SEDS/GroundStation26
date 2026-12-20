# Firmware updates over SEDSnet (OTA)

The station updates a board through one flow for every board, whatever its
receiver takes. An update is one of three kinds:

| Kind | What the board gets |
| --- | --- |
| `firmware` | the application: the image linked for the board's target slot, or a LaunchCore delta on a delta receiver |
| `bootloader` | the bootloader alone (a LaunchCore bundle with no application) |
| `full` | one bundle with the bootloader and the application for the target slot; the bootloader updates itself, then starts the new application |

`auto` (the default) sends `full` when the file has a bootloader the board
needs and can take, and `firmware` otherwise, saying why the bootloader was
left out. It never takes the single-bootloader risk by itself (below), and it
sends a bootloader only from a `.seds` package that names the board. A raw
bundle names no board, so its bootloader never goes: `auto` leaves it out, and
`bootloader` or `full` from a raw bundle is refused (its firmware may still go
as `firmware`).

Code: `backend/src/firmware_update.rs` (jobs and the stream exchange),
`firmware_update/package.rs` (files), `firmware_update/plan.rs` (what to send,
refusals), `firmware_update/gate.rs` (when OTA is refused at all),
`firmware_update/interlock.rs` (what an update refuses while it runs). Routes:
`backend/src/web/firmware_routes.rs`, listed in
[api.md](../frontend/api.md#firmware-ota-endpoints) and
[backend-contract.md](../backend-contract.md#firmware-ota).

## Files

The upload is a `.seds` file, recognised by its content:

- a **`.seds` package** (a ZIP with `manifest.json`, LaunchCore
  `docs/seds_package.md`, format 1): every slot image and maybe a bootloader
  bundle. The station refuses an unknown `format`, a `board` that is not the
  target (`ValveBoard26`, `Valve_Board26`, `VB` all name the Valve Board), and a
  member that does not match its SHA-256. The board never sees the archive: the
  station sends it the parts.
- a **LaunchCore delta** (what the 2026 board builds write as `<board>.seds`
  today): `firmware` only.
- a single **application image** or **bundle**.

`POST /api/firmware/inspect` says what a file holds without talking to a
board.

## Receivers

Every board's receiver listens on SEDSnet P2P stream port 4510. Before
anything but a delta firmware update, the station sends STATUS (`0x05`) and
reads the answer:

- **13 bytes: delta receiver** (the 2026 boards). It takes LaunchCore deltas
  into its staging area and nothing else. A delta firmware update sends the
  same requests as before: no STATUS, BEGIN_DELTA (`0x01`, u32 size), CHUNKs
  of at most 112 bytes, FINISH. Two things differ: the gate is checked before
  every chunk, and a cancel or failure once BEGIN has been sent sends ABORT
  once (the earlier code could send it twice). That includes a BEGIN whose
  answer is lost (a timeout or a dropped stream), since the board may have
  begun.
- **32 bytes: slot receiver** (H7-Prototype `docs/protocol.md` section 4). It
  reports its active and target slot, the target slot's base, the running
  application and bootloader versions and its bootloader layout (one
  bootloader, or two copies, and whether the running copy is on trial). BEGIN
  carries a kind: 0 for an application image, 1 for a bundle. Chunks are
  multiples of 32 bytes (the station sends 96).

The last answer per board is kept and served (`receiver` in
`GET /api/firmware/targets`); `POST /api/firmware/targets/{board}/probe` asks
again. A probe is STATUS only and writes nothing.

## What is sent (LaunchCore `docs/seds_package.md`)

1. The image whose slot base is the board's target slot.
2. The bootloader too, when the file has one **newer** than the board runs
   **and** the board can run it: a bootloader linked to run from RAM needs a
   board with two bootloader copies, one linked for internal flash a board
   without (LaunchCore `docs/two_bootloader_copies.md`). Otherwise it is left
   out (`auto`) or the request is refused (`bootloader`, `full`), with the
   reason.

## Refusals

Nothing is written when the station refuses. Refusals that need no board come
back on the request (HTTP 400/409); the rest end the job in phase `refused`
after the STATUS answer.

| Situation | Result |
| --- | --- |
| A sequence or launch is under way (see the gate below) | 409, or `refused`; mid-transfer: `failed`, the board is told ABORT, FINISH is never sent |
| Package for another board, unknown format, damaged member | 400 |
| `bootloader`/`full` and the file has no bootloader; `firmware` and it has only one | 400 |
| `bootloader`/`full` from a raw bundle (no `.seds` package naming the board) | 400: only a package naming the board can carry a bootloader |
| Delta receiver and anything but a delta firmware update | `refused`: "takes LaunchCore deltas only" |
| Slot receiver and a delta | `refused` |
| Bootloader not newer than the board's | `refused` (`auto`: left out) |
| RAM-linked bootloader, board with one bootloader | `refused`: the board needs the first stage over SWD once |
| Flash-linked bootloader, board with two copies | `refused` |
| The running bootloader copy is on trial | `refused` for `bootloader`/`full` |
| The running application is an unconfirmed trial (no target slot) | `refused` for `firmware`/`full`; `bootloader` alone may go |
| **Board with one bootloader** and a matching bootloader | `refused` unless the request carries `X-Firmware-Accept-Bootloader-Risk: single-copy` |

**One bootloader is a risk.** With one bootloader in sector 0, a power loss or
reset while it rewrites itself leaves a board that only a debugger (ST-Link)
can repair. LaunchCore allows it; the station sends it only when the operator
asks for it explicitly with the header above. `auto` leaves it out and says so.
The job's `notes` record the accepted risk.

The board has the last word: it checks the signatures on the images and the
bootloader, the bootloader version and the slot, and refuses what it cannot
take. The station's checks give the clear message first.

## The OTA gate

OTA (updates and probes) runs only while nothing is under way. It is refused
while:

- the station is in any flight state but Startup or Idle;
- the launch clock runs (T- or T+);
- a Launch is pending, admitted or sent;
- the Valve Board reports a fill/launch sequence, or its last report said so
  and is no longer current, or it is in the address book but has not reported
  its sequence state since the station started;
- the FC reports a phase other than Startup or Idle, AB or VB still report
  Launch (the launch latch), or a board reports Abort (the readers of the HITL
  reset block);
- a GSE sequence, turbocharge or cold flow runs, an automatic abort is being
  recorded, or the station shuts down (everything that holds a station mode
  change, `station_mode_switch::station_busy`).

The gate is checked at admission, before BEGIN, before every chunk and before
FINISH. A refusal once BEGIN has been sent sends ABORT before any further chunk
and never FINISH; a GSE lock still held after the short retry counts as a refusal. It
only reads state. Nothing in OTA starts on its own: every job and probe is one operator
request. Cancel is never gated.

## The interlock while an update runs

The gate keeps an update from starting or going on while something runs; the
interlock works the other way. From just before BEGIN until the job ends (done,
failed, cancelled, refused, or the station gives up), the station refuses, for
the board being updated:

- the operator's valve and actuator commands to it: Pilot open, Vent close and
  Dump close on the Valve Board; Nitrogen or Nitrous open, Igniter on, Igniter
  sequence and Retract plumbing on the Actuator Board. Commands to other boards
  pass.
- every GSE/fill sequence start while the Valve Board or the Actuator Board
  updates (the sequences command both): Fill, Continue fill sequence, Valve
  self test, Nitrogen test, Supercharge and Auto cold flow.

`POST /api/command` and the WebSocket answer 409 (or a notification) with
"`<command>` refused: firmware update `<id>` to the `<board>` is running; ...".
The controller fence (`gse::queue_controller_with_launch_revision`) refuses
again at send time with the same reason, so a command admitted before the update
began and dispatched after it is refused too.

**Never refused**: ABORT, Launch, every flight-computer command, Pause and
Cancel of a sequence, and the abort-safe directions (open Vent or Dump; close
Pilot, Nitrogen or Nitrous; Igniter off; the Actuator Board abort). They never
read or wait for the interlock. A safe direction sent to the board being
updated, or an ABORT (requested and still pending, requested since the job was
admitted, or the station Abort latched), **cancels the update**: before its next
chunk and before FINISH the job sends ABORT to the receiver, never FINISH, and
ends `cancelled` with the reason, so the board does not reset and keeps the safe
outputs. With an ABORT pending or the station Abort latched, a new update is
refused before BEGIN. That also means a board cannot be reflashed to recover
from an Abort until Reset all boards clears the latch.

**No window between the check and the send.** The interlock is set under the
GSE dispatch gate (which every sequence start holds while it is admitted) and
before the last gate check ahead of BEGIN: a sequence admitted before it is seen
by that check, and one after it is refused. A valve command holds the
interlock's lock from its check until its packet is queued, so it was queued
before the update began or is refused. The state stays set through FINISH, so
nothing is admitted between the FINISH check and the FINISH send. A guard
clears it on every end of the job, a panic or a dropped task included. Engaging
waits at most 2 s for the dispatch gate (refused otherwise), and an Actuator
Board update is refused while a plumbing retraction still moves.

**Still not blocked:**

- a valve opened before the update began stays open, and FINISH resets the
  board (outputs go to their reset state): close what you opened first;
- a safe direction or ABORT never waits, so one sent while FINISH is already on
  its way cannot stop the reset; the job then still ends
  `prepared_reboot_unverified` and its message and `notes` say so: check the
  board and send the safe commands again;
- flight-computer commands during an FC update, DAQ DAC commands and Actuator
  Board plumbing-drive settings are not refused;
- automatic station outputs: the safe ones (supply closes, the overpressure
  relief) always go out. A non-safe automatic effect sent through the
  controller fence (a sequence opening a valve) would be refused, but that
  cannot happen in practice: a running sequence refuses the update, and no
  sequence starts while it runs;
- two Valve Board commands bypass the fence and still reach a board under
  update: the current zero (`POST /api/valve_board/current_zero`) and the
  overpressure acknowledgement. Neither moves a valve;
- the Actions controls stay enabled; a press is refused with the reason.

## What a job reports

`GET /api/firmware/updates/{id}`: `update_kind` (asked for), `selected_kind`,
`protocol` (`delta` or `slots`), `artifact_kind` (`launchcore_delta`,
`launchcore_image`, `launchcore_bundle_bootloader`, `launchcore_bundle_full`),
`app_version`, `bootloader_version`, `notes`, `receiver`, the phase and
progress. `prepared_reboot_unverified` still means only that the board accepted
FINISH ([firmware-update-truth.md](firmware-update-truth.md)).

## Boards today (December 2026)

| Board | firmware | bootloader | full |
| --- | --- | --- | --- |
| FC, RF, PB, VB, GB, AB, DAQ | yes: delta | board firmware work | board firmware work |
| H7-Prototype | yes | yes (two copies) | yes |

All boards now run LaunchCore 4.0.0 with delta receivers and one bootloader in
sector 0, with no bootloader staging area. Only the H7-Prototype has a slot
receiver. Bootloader and full updates on the other boards need board firmware
with a LaunchCore bundle receiver (`launchcore_bundle_update_*`), a bootloader
staging area and a 32-byte STATUS answer. While a board has one bootloader,
every bootloader update on it is the single-bootloader risk above. The file
formats did not change between 3.3.0 and 4.0.0, so a board that gains a slot
receiver gets bootloader and full updates without a station change (the
station reads from the bundle whether a bootloader runs from RAM and needs two
copies). H7-Prototype is not a station target today (it updates from h7-ui
over USB); it is the reference for the slot receiver.
