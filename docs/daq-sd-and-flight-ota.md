# DAQ SD sessions and Flight Computer OTA

GroundStation retains `DAQ_LOG_CLOCK` with its other network variables in
`backend/data/network_variables.json` (or `GS_NETWORK_VARIABLE_CACHE`). It is
published to `SD_CARD`, the fill-system logger endpoint, as two little-endian
u64 values: session ID and absolute network-UTC close deadline. Zeroes reset
normal recording. This endpoint does not represent storage on Actuator.

Launch acceptance starts a DAQ launch file. Valve's sequence confirmation and
Pilot-open T0 correct the deadline without changing the session ID. The deadline
is T0+20seconds, including the countdown before T0. Persisting the absolute
deadline prevents a GroundStation service restart from extending the run.
DAQ subscribes using SEDSNet network variables, so reconnects retrieve the cached
value. DAQ accepts only newer authoritative T0 revisions before closure. Retained
replays cannot extend or reopen a completed session. At the cutoff
it drains admitted launch rows, closes the launch files, and routes new records
to ordinary SD files while acquisition and network telemetry continue. Duplicate
values do not create another file. Update DAQ firmware as well
as GroundStation to use this protocol.

Flight Computer is now an available OTA target, but first needs the new combined
bootloader/application image installed over a wired programmer. Its staging area
is only 16 KiB; only deltas which fit can be sent through the OTA UI. A full-image
`.seds` fallback is not a live OTA upload. Use a wired factory flash when a delta
does not fit, or when the installed base image differs.
Its receiver takes deltas only, so bootloader and full updates are refused
with that reason ([backend/firmware-update.md](backend/firmware-update.md)).

Validation: backend HITL tests exercise retained launch-clock delivery across
router recreation, disk-cache restart, T-minus/T-plus deadline conversion and OTA
target eligibility. Firmware tests cover the receiver and real LaunchCore delta
installer independently. Physical SD power loss and hardware OTA still require
hardware qualification.

The retained `daq_log_clock_stamp` is a dedicated packet revision saved with
the16-byte value. Changed values advance it monotonically even if UTC moves
backwards; cached publications reuse it exactly. Startup restoration from the
launch-clock journal must restore the literal pair and stamp before the initial
network-variable seed. Conflicting existing revisions fail closed rather than
being overwritten or relabelled with a new timestamp. No new SDK/application
type IDs or DAQ clock payload schema are introduced.

## Which launch file the station fetches

DAQ firmware names each launch file after the network UTC when it opened it,
at Launch acceptance: `/LAUNCH/DAQ_LAUNCH_<ms>_<n>.CSV`. Every Launch makes a
new file, a refused or aborted one too. After a launch, HITL or ground-test
capture is saved, the station lists `/LAUNCH` (all entries, see "Complete
listings" in [backend/sd-network-download.md](backend/sd-network-download.md))
and downloads only the closed files whose name time lies between 60 s before
the capture's start and 5 s after its end. Captures of the last 24 h that have
no DAQ launch file yet are matched; a file with another name pattern is not
fetched automatically. A downloaded file attaches to its capture only if its
network-UTC rows overlap the capture window, and each attachment queues the
burn report recompute.

Each owed capture gets a verdict in its manifest, `details.daq_launch_file`:
`{state, message, checked_at_ms, listed}` with state `attached`,
`still_open` (the file is still being written), `not_attached` (fetched, but
its rows do not cover the window or the download did not finish) or
`none_matching` ("No DAQ launch file for this launch", naming the files the card
lists). While a capture is still owed, the station lists the card again every
60 s, at most 5 rounds within an hour. `GET /api/sd_download` shows the last
state as `launch_fetch`. A download job shows `complete` only after its file
was offered to its capture, so the round that fetched it records `attached`
at once (until to-do 700 a round could see `complete` a moment before the
attach and record `not_attached`, then list the card again; on the last round
that wrong verdict stayed).

At the 2026-12-13 16:22 fire the DAQ (d4ac670) listed only the first file of
each folder, so the station saw only the refused 13:53 launch's file and
fetched it; the 16:22 file had to be uploaded by hand. The listing and the
time match above prevent both.
