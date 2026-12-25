# Launch gate

Rylan's rule (msg205): a change to the station may not change a Launch. The
command, its acceptance, its timing, the igniter/Pilot sequence and what the
station does after Launch stay as they were. The launch gate checks this. It
runs the same trace test in two or more versions of the station and compares
the results (to-do 297).

## Running it

```
python3 scripts/launch_gate.py --ref cfc98f99 --ref origin/dev --current
```

- `--ref REF` exports a git revision (`git archive`, so no worktree is left
  behind) into a temporary folder.
- `--current` uses this checkout as it is, including uncommitted changes.
- The first version you name is the reference. Each of the others is
  compared with it.
- Each version is built and traced in Normal and in Test Fire. The output goes
  to `target/launch-gate/`: one `.trace` and one `.log` per version, and
  `summary.txt`.
- Exit status:
  - 0: every version built, every case ran and passed in both modes, and
    every trace is equal.
  - 1: the traces differ. The summary lists each difference.
  - 2: a version did not build, a cargo run exited with an error (a failed
    case included), or a case or mode is missing from a version. Nothing is
    compared then, and `IDENTICAL` is never printed.
- The expected cases are read from the trace test's `gate!(name, Case)` lines.
  Every one of them must appear in Normal and in Test Fire in every version.
- Builds: every version builds in its own folder inside `CARGO_TARGET_DIR`
  (or `target/`): `launch-gate-<version>` (for example
  `launch-gate-origin_dev`), and `launch-gate-current` for `--current`. No
  version shares a build folder with another version or with a plain cargo
  run, so an exported version's newer file times never leave a stale library
  behind. The exported versions' folders are removed at the end
  (`--keep-targets` keeps them). A build per version takes a few minutes.
- Expected notes: `scripts/launch_gate_expected.json` lists operator notes
  that the version under test (the last version named) may add. It is
  reviewed with the code that adds a note. Each entry is kind `NOTE` with an
  exact text prefix and a reason. A note in the version under test that
  starts with a listed prefix, where the reference's trace of that case has
  no note with that prefix, is left out of the comparison and listed under
  `EXPECTED NOTES`. The verdict then reads
  `IDENTICAL (commands, packets, states); N expected notes`. Any other note,
  and any packet, state, press, order or payload difference, still fails.
  Packets can never be listed: an entry of another kind, or one without a
  prefix, makes the gate exit 2. The one entry today is the round-4 notice
  "Board offline since the launch: automatic abort off until heard:" (a board
  that goes down after a launch only warns; display only).
- Load: when the only differences of a version are times, that version and
  the reference are traced once more (the reference once for all versions)
  and the second runs decide. A difference in packets, order,
  payloads, notes or states is never retried.
- `tests/test_launch_gate.py` is the script's self-test (it runs with the
  other Python tests). It checks that a failed build, a failed cargo run or a
  missing case gives status 2 without `IDENTICAL`, that a changed payload,
  an extra packet and a 60 ms time shift each count as a difference, that
  times are measured from the press, that a time-only difference is traced
  once more (and only that), that every version has its own build folder,
  that press-internal time jitter passes and is reported while a
  press-internal order, payload or count difference fails, an entry inside
  the press in one version only is timed, a press (or one of its entries)
  slower by more than 250 ms fails, and a 60 ms shift after the press still
  fails, and that an expected note passes and is listed, an unlisted note fails, an
  expected note never hides a packet difference, applies only to the version
  under test, and that only kind `NOTE` can be listed.

On its own, the trace test runs like any other backend test:

```
cargo test -p groundstation_backend telemetry_task::tests::launch_gate -- --test-threads=1 --nocapture
GS_TEST_STATION_MODE=test_fire cargo test -p groundstation_backend telemetry_task::tests::launch_gate -- --test-threads=1 --nocapture
```

## What is traced

The test is `backend/src/telemetry_task/tests/launch_gate.rs`. The script
copies this file into every compared version, so it may use only test seams
that exist in all of them (from cfc98f99 on). Each case runs in its own
process. It uses the production Launch handlers (the worker's dispatch of a
queued Launch, with zero before Launch off), a real SEDSnet router with warm
Actuator/Valve Board peers and the armed fixture the other Launch tests use.
The safety supervisor runs as it does at the station. One extra router side
records every packet the station writes to the Valve Board, Actuator Board,
flight computer and FLIGHT_STATE endpoints. That side takes no part in reliable
delivery, so each send by the station shows once and SEDSnet's own
retransmissions do not.

| Case | What happens | Covers |
|---|---|---|
| `accepted` | Launch is pressed. A second press follows 1 s later. At 2 s the Valve Board's sequence status starts the T-clock. From 4 s on, the Valve Board, Actuator Board, Gateway and DAQ go silent, and the DAQ reports GENERIC_ERROR every 0.5 s until 19 s, which is longer than any lost-board limit. | The commands sent, their order and their times. The refusal of a second press. The T-clock start. That no automatic ABORT and no other command follows after Launch (the test fails if an ABORT is written). The station state after Launch. |
| `refused_vent_open` | Vent is reported open. Launch is pressed. | Denial: the reason, no packet. |
| `refused_after_automatic_abort` | An automatic abort is latched. Launch is pressed. | Denial: the reason, no packet. |
| `valve_board_near_limit` | The Valve Board has been silent for 11.5 s when Launch is pressed, and stays silent for the 4 s traced. Every other board is heard. | The lost-board limit (12 s) passes while the press is admitted (recording start, the preflight and the Fire record in `telemetry_task/launch.rs`). No automatic ABORT may follow; the test fails if one is written. |

Each trace line starts with `LAUNCH_GATE|<case>|<mode>|`:

- `PKT|<ms after the press>|<type>|<sender>|<endpoints>|<payload hex>`. The
  stamp is left out because it is the clock.
- `NOTE|<ms>|<text>`: the notifications the operator sees, in order.
- `PRESS|first|<ms>` and `PRESS|second|<ms>`.
- `STATE|<point>|launch=…|abort=…|flight=…|clock=…|allowed=…`: the Launch and
  Abort indicators, the flight state, the T-clock, and which of Launch, Abort,
  Igniter, Pilot, Dump, Vent, Nitrogen, Nitrous and Cancel Fill the action
  policy allows. This is read before the press, after it, at the T-clock start,
  when the boards are lost, and at the end.

Two traces are equal when they have the same packets in the same order (type,
sender, endpoints and payload), the same notes, presses and state lines, and
packet and note times after the press within 50 ms of each other
(`--tolerance-ms`). Times after the press are measured from the moment the
first press returned (`PRESS|first|<ms>`), so a press that takes longer on a
loaded machine shifts nothing after it. The time is signed: an entry just
before the return counts as a few ms before it, so an entry on the boundary
(just inside in one version, just after in the other) compares as equal.

The entries the press itself writes (before it returned, in both versions)
are compared by count, order, kind and payload. Their times only show how
long the press's own work, disk writes included, took on that machine: gaps
of 51-114 ms were seen between unchanged versions (cfc98f99 and dev). So
they, and the time the press took to return, need to agree only within
250 ms (`--press-bound-ms`); a slowdown added in the press handler beyond
that fails. Their gaps are reported in their own section,
`PRESS-INTERNAL TIMES` (the number of entries, the largest gap, and each gap
over the 50 ms tolerance), so a smaller slowdown stays visible. An entry
inside the press in one version only is compared by its time from the press
like any other entry, so moving a packet out of the press fails. The runs use real time; after the press the jitter seen
between versions is about 5 ms on an idle machine.

## Limits

- The igniter and Pilot are switched by the Valve and Actuator Boards (VB
  drives the sequence after the station's `VALVE_COMMAND Sequence`). The
  station's part of that sequence is the Launch packets, the T-clock and its
  lock-out of other commands, and those are traced. The boards' own timing is
  checked in the firmware and simulator suites, not here.
- After the press the peers do not answer: their acknowledgements are not
  simulated. The station therefore sees its Launch go out with no board
  answer, the same in every version.
- A Launch the boards deny is not traced: the Valve Board starting its
  sequence only with the Actuator Board's acceptance (msg210) is decided on
  the boards. The harness has no board model after the press (see above), and
  adding one would mean simulating the AB and VB launch handshake. This is a
  known gap; the firmware and simulator suites cover the boards' side.
- An operator's ABORT after Launch is not traced. Its approved changes
  ("an ABORT beats an older Launch", the button lock) are not Launch changes
  and have their own tests.
- Zero before Launch (opt-in, off by default) is not traced.
