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
`firmware_update/interlock.rs` (what an update refuses while it runs),
`firmware_update/picofi.rs` (the Pico-Fi bridge, [below](#pico-fi-bridge-updates)). Routes:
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

## Pico-Fi bridge updates

The Pico-Fi (the RP2040 Ethernet bridge of the fill box link) is one more
target, `PICOFI`, in the same routes and job list. It is listed only on a
station with a Pico-Fi link (unavailable, with the reason, when more than one
is open). It takes signed `.pfw`
bundles (Pico-Fi `OTA.md`: 128-byte header with `PFFW`, the version, the role
and an Ed25519 signature, then the image of at most 512 KiB). The station
checks the shape of the file; the Pico checks the signature, the key and the
role and refuses what is wrong.

Code: `backend/src/firmware_update/picofi.rs` (protocol and jobs),
`backend/src/picofi_ota_port.rs` (frames on the link),
`backend/src/web/firmware_routes/picofi.rs` (routes).

**Transport.** The update requests and replies are `B6 4F` frames (u16 LE
length, payload) on the Pico-Fi TCP link, beside the bridge data (`B5 4E`).
That works the same in both link modes: the station's hosted server that a
client-role Pico connects to (the default fill box setup), and the station as
client of a server-role Pico. The station sends one request at a time and
waits for its reply while bridge data keeps flowing both ways. The socket
worker always sends a waiting bridge frame first; an update frame goes only
when no bridge frame waits, from its own one-frame queue, so it never takes a
bridge queue slot and at most one update frame (at most 1034 bytes) is ahead
of a bridge frame. Replies go to their own channel and are dropped, never
waited for, when nobody reads them. A request that times out before the
worker took it (the link stayed busy with bridge frames) is withdrawn from the
queue and never sent: the worker claims each request's id before writing it,
and the waiting side takes the claim back on timeout. Its status then says it
was withdrawn and not sent; a request the worker already took went out and
only its reply is missing ("timed out waiting for the Pico-Fi reply"). ABORT, Launch and every other command are
bridge data and pass exactly as before. A Pico without update support drops
the connection when it sees a `B6` frame (it reconnects at once); the station
sends update frames only on an operator request.

**Upload** (`POST /api/firmware/flash/PICOFI`, a job): BEGIN with the header;
the reply says how many bytes the Pico already holds, and CHUNKs of 1024 bytes
go from there; then END, where the Pico checks the signature. The job ends
`staged`: the Pico holds the verified update and keeps running the old
firmware. A lost reply is resent (BEGIN, CHUNK and STATUS are safe to repeat;
a lost END reply is checked with STATUS). When the link drops, the job waits
up to 60 s for the Pico to reconnect and begins again where the Pico stopped
(notes: `reconnected; resumed at byte N`). A job that fails or is stopped by
the gate leaves the Pico's copy in place: uploading the same bundle again
resumes (`resumed at byte N`). Cancel (`/api/firmware/updates/{id}/cancel`)
and Abort send ABORT, which discards the Pico's copy.

**Install** (`POST /api/firmware/targets/PICOFI/install`): STATUS first; with
nothing staged it is refused and INSTALL is never sent. Then every Valve and
Actuator Board in the topology must confirm by its own state that it is at rest
(the link hold, [link-hold.md](link-hold.md)); INSTALL goes only once every one
holds, read twice 200 ms apart, otherwise Install is refused with the board's
reason and the other holds are cancelled. INSTALL is sent once
(never resent: a lost reply can mean the Pico is already restarting, so the
holds stay and each board ends its own when the link returns). An INSTALL
withdrawn before it went out fails with "Install did not happen and the
Pico-Fi keeps running its firmware" and the holds are cancelled. The job
ends `prepared_reboot_unverified`: the Pico restarts about 0.5 s after the
reply, the bootloader swaps the firmware (estimated 20 to 60 s, not measured)
and the new firmware runs on trial until it has booted and is responsive;
otherwise the bootloader rolls back. During that time the bridge link and
every board behind the Pico are away from the station; the link going down is
expected (Rylan, December 2026). Probe again once the link is back.

**When it is refused.** Upload, probe and Install use the board OTA gate
itself (`gate::for_state`, the same `ota_refusal` function, not a copy):
whenever a board update would be refused, so are they, with the same reason
(Rylan: "the install should be blocked by the gs whenever other ota updates
are blocked"). The gate is checked at admission, before every chunk, before
END, before the boards are asked to hold, and again right before INSTALL
(with the holds). A gate stop during an upload leaves the
Pico's copy for a later resume (no ABORT: nothing restarts without Install).
Only one OTA job or probe runs at a time, boards and Pico-Fi together. Abort,
Confirm and Cancel are never gated: none restarts the Pico.

**Bridge-link updates need no password**; the Pico's web page and HTTP API
have their own (Pico-Fi side).

**What the boards behind it see.** The Pico's flash writes stop it for up to
400 ms per 4 KiB received, so on UART roles some telemetry frames from the
gateway are lost while an upload runs (the SEDSnet framing recovers). That is
accepted while the update completes.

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
