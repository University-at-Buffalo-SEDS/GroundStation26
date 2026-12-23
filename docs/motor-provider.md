# Motor provider and grain (`backend/src/motor_provider.rs`)

The station predicts a burn in three places:

- the burn report's **Predicted** column and overlay (`burn_report.rs`);
- the live motor prediction's `provider_burn` ([live-prediction.md](live-prediction.md));
- the reruns of saved fires (flight review of a fire archive record, `flight_review.rs`).

All three ask one **motor provider** with one **grain**. The provider and the grain are part of every
prediction, so a prediction never silently uses a model or a grain nobody chose.

Advisory only: nothing here sends a command or changes station state. No checklist item, timer or
setting acts by itself; the pre-fire checklist only **shows** the grain (`setup.grain` below), and the
grain is set on its settings card.

## Providers

| Provider | When | Label |
|---|---|---|
| `flightforge` | The FlightForge program is installed and answers its station API | `FlightForge <version>` |
| `built-in` | Otherwise: the station's hybrid model with the private motor data files ([motor-data.md](motor-data.md)) | `Built-in model` |

The station runs FlightForge as a **separate program** and never links it. FlightForge, its motors and
its CEA tables are private and are never in this repository, its images or its tests (the tests use a
fake program with invented answers).

When FlightForge is **not installed** (no program file), the station uses the built-in model and says
nothing about FlightForge: `inactive_reason` (`motor_provider.reason`) is null, and no warning, alert,
log warning or burn report note mentions it; the burn report's provider label is "Built-in model".
When FlightForge is installed but does not answer, the station uses the built-in model and its one
status is the reason, in the provider's own place (`motor_provider.reason`, the motor prediction
card), never an alert: "FlightForge is installed but not usable: ...", naming the program by its file
name, never its absolute path. When FlightForge is the provider, the reason says what it predicts,
the Simulator page's runs included (docs/simulator-runs.md). The Simulator page is the one place that
says, once and plainly, why it runs the built-in model when FlightForge is installed but cannot be
used (`model.reason` below); with FlightForge not installed it says nothing about it either. When FlightForge is installed but a run fails (timeout, refusal), that prediction
is refused with the reason; the station does not switch models for one run.

A failed run is not repeated at every recompute: the same prediction waits 30 s after a failure,
doubling with each failure in a row up to 10 min, and is then tried again. A refusal belongs to its
conditions; a crash, timeout or broken answer belongs to the program and motor, so other conditions
wait too. A cancelled run is not counted. Burn reports (live and saved) are computed on the blocking
pool, off the 1 s capture task, so a FlightForge run never holds up saving or persisting captures.

### Configuration

| Variable | Default | Meaning |
|---|---|---|
| `SEDS_FLIGHTFORGE` | `data/flightforge/flightforge` | The FlightForge program |
| `SEDS_FLIGHTFORGE_DATA_DIR` | `data/flightforge` | Its data folder: `motors/NAME/` (each `motor.json`, `case.yaml` and the files they name) and `cea/` (the CEA tables) |
| `SEDS_FLIGHTFORGE_TIMEOUT_S` | `30` | The longest one run may take; a late run is killed |

Relative paths are under the station's working directory, as for the motor data: with Docker Compose
`./data` is mounted at `/app/data`, so the defaults are `GroundStation26/data/flightforge/...` on the
host. The provider is checked at start and again at most every 30 s when it is asked for, so
installing or removing FlightForge needs no restart.

### Installing FlightForge

The station build installs FlightForge itself (`scripts/flightforge_install.py`). Beside a station
build (`./build.py`, `./build.py --backend-only`, `./build.py docker`, each with or without
`--remote HOST`), in a process of its own, it:

1. gets the private repository `University-at-Buffalo-SEDS/SEDS-FlightForge` at its newest release
   of the major version this station supports (see **Which FlightForge** below). A clone of FlightForge already on the machine comes first: beside the
   station checkout (`../SEDS-FlightForge`), `~/Documents/Git/SEDS-FlightForge` or
   `~/SEDS-FlightForge`, if its `origin` is University-at-Buffalo-SEDS/SEDS-FlightForge. The program is
   built from a detached `git worktree` of that clone in `~/.cache/gs26-flightforge/worktree`, which
   shares the clone's objects (nothing is copied). Only when the clone lacks the release's commit does
   it run `git fetch origin refs/tags/<tag>`, with its own remote and settings: its `core.sshCommand` (on the Pi the
   deploy key `~/.ssh/flightforge_deploy`), an HTTPS credential helper, normal negotiation. That changes
   only its `FETCH_HEAD` and objects, never its branches or working tree. When the worktree is at the
   release already (no tracked file changed), nothing is fetched or checked out: the fetch step takes
   well under 5 s apart from listing the tags. Without a usable clone the release is fetched over SSH with the machine's own key or agent
   (`~/.ssh/config`, `core.sshCommand`, never a prompt; `GS26_FLIGHTFORGE_REPO` may name a host alias)
   into the installer's own cache `~/.cache/gs26-flightforge/SEDS-FlightForge`. After a successful
   install from a worktree, that old full cache is removed (only that folder; the build says so);
2. builds `flightforge` for the station: with `--remote HOST` on HOST through FlightForge's own
   `build.py --remote` (Ubuntu 24.04 glibc, which the station's Debian container runs); for the Pi on
   an x86-64 computer with its `build.py pi`; otherwise natively. It builds into its own target folder
   (`~/.cache/gs26-flightforge/target`, whatever `CARGO_TARGET_DIR` says) and installs the program only
   if it names the release's commit. The same commit for the same target is not built again;
3. once the station's own build and install are done, installs the program as `data/flightforge/flightforge`, each motor folder as
   `data/flightforge/motors/NAME`, every CEA table a motor names (`surface`, also in its grains) into
   `data/flightforge/cea/`, and each print file at the relative path the motor names it by. It writes
   `data/flightforge/INSTALLED.json` (commit, `tag` (the release, null for a commit or branch asked
   for), target, motors, files). Motors and files that an earlier install recorded and this FlightForge
   no longer ships are removed; nothing else in the folder
   is touched.

**Which FlightForge.** The station supports one FlightForge major version, declared once: the
backend's station API version (`API_VERSION` in `backend/src/motor_provider/flightforge.rs`, now 1),
which the installer reads (`FLIGHTFORGE_MAJOR`). The build lists the repository's `v1.*` tags (`git
ls-remote --tags`, through a local clone's own origin first) and installs the newest `vMAJOR.MINOR.PATCH`
tag by semver order, not string order (`v1.10.0` is newer than `v1.9.0`). Pre-release tags
(`v1.5.0-rc.1`) are skipped unless `GS26_FLIGHTFORGE_PRERELEASE=1`; a release is newer than its
pre-releases. There is no pinned commit to bump: a new FlightForge release is installed by the next
build. The commit the tag names is fetched and checked (a tag that moved while it was fetched is
refused).

To test another FlightForge (its dev branch, a commit, an older tag), give `flightforge_ref=REF`
(`./build.py flightforge flightforge_ref=dev`) or `GS26_FLIGHTFORGE_REF=REF`; nothing else ever installs
a branch. With no release of the supported major, or when the tags cannot be listed (no access, no
network), the build says so in one line and installs nothing; it never falls back to a branch. An
earlier install stays as it is and in use, and the block at the end says so (see below).

The station checks again when it starts FlightForge: it sends `describe` with its API version and
refuses an answer of another major ("FlightForge is installed but not usable: FlightForge
(flightforge) speaks station API version 2; this station needs 1. ..."); it then uses its built-in
model, and the Simulator page shows that reason once. The installer's Verify step makes the same
check before it reports success.

**What runs when.** The fetch starts with the build (it uses only the network and the disk). The
FlightForge build starts as soon as the fetch is done and runs beside the station's frontend and
backend builds, at a lower priority so that the station build is not slowed much:

- built here (native or `pi`): FlightForge's `build.py` runs under `nice -n 10` and, where there is
  one, `ionice -c3` (idle I/O class), with `CARGO_BUILD_JOBS` of half this computer's cores (at least
  2) unless `CARGO_BUILD_JOBS` is set;
- with `--remote HOST`: its remote command runs on HOST under `nice -n 10` and `ionice -c3` (if HOST
  has it). The compiler runs in a container, which dockerd starts outside that process tree, so its
  `docker run` also gets `--cpu-shares=256` (the station build's container has Docker's default 1024)
  and `CARGO_BUILD_JOBS` of half HOST's cores (at least 2), unless `CARGO_BUILD_JOBS` is set here (it
  is passed on as it is). `build.py`'s remote build has no other concurrency or memory guard on HOST.

The install waits until the station's build and install are over, so it never writes `data/` while
the station installs into it; its section shows "waits for the station build to finish" meanwhile.
After a failed station build FlightForge still finishes (and installs), and the build then fails for
the station's reason; Ctrl-C stops both.

Which program it builds: on the Pi, and with `pi_build` or `--remote`, a 64-bit ARM program with
Ubuntu 24.04's glibc 2.39, which the station's Debian container (glibc 2.41) runs. `./build.py docker`
on an x86-64 computer without `--remote` builds natively for that computer; when its glibc is newer
than the container's 2.41 the step refuses with that reason instead of installing a program the
container cannot start. Inside a container or image build the step does nothing and says so: the
program and its data go only into the host's `data/` folder.

It is optional: when the repository cannot be fetched (no key), or the build fails, the build prints
why and finishes; the station uses its built-in model and shows nothing about FlightForge. The
station picks up an installed FlightForge within 30 s, without a restart.

**In the build's progress view** FlightForge is a third section below Frontend and Backend, shown
from the start ("waiting (optional)") whenever the step will run (not with `no_flightforge` or `rrls`,
not inside a container). It runs beside the station build, at the lower priority above, and its
steps update live while the station builds; it ends in the view as soon as it is done. It has the
same rows, times, sizes and estimates ("about N min left", "last time") as the Backend section:

| Row | `--remote HOST` | pi / native |
| --- | --- | --- |
| Fetch source | lists the release tags, then the worktree or cache at the release; the header shows `flightforge v1.4.0 <8 hex>` (the commit alone for a commit or branch asked for) | same |
| Container/toolchain | one `ssh HOST docker image inspect` (shared login, never a prompt) for FlightForge's compiler image, named after its Dockerfile hash: "compiler image ready", or "preparing compiler (once)" while HOST makes it (Ubuntu 24.04, apt, rustup; some minutes, first use only) | (none) |
| Sync source | the sources sent to HOST, with their size (about 3 MB; no CEA tables, motors or print files) | (none) |
| Compile | "N/M crates, compiling CRATE, last time X" from cargo's JSON messages | same, labelled Compile (pi) or (native) |
| Copy back | the program coming back, with its size | (none) |
| Check commit | the program names the release's commit | same |
| Wait for station build | the time its install waits for the station's own install (skipped when there is nothing to wait for) | same |
| Install motors and CEA data | the summary lists the program, the motors folder and the CEA data with path and size | same |
| Verify | the installed program answers the station's `describe` (FlightForge version and station API, as the station starts it) and names the commit; a program built for another computer is only checked for the commit | same |

The rows come from FlightForge's own build: with `FLIGHTFORGE_PROGRESS=1` it prints `FFSTEP {json}` lines
(sync with its size, copy progress, the compiler image, compile, copy back) and cargo's JSON messages,
which `scripts/flightforge_install.py` (`BuildProgress`) feeds into the same events as the station's
builds. An older FlightForge without these lines still installs: its build shows as one Compile row
(the log and the row's note say so), with Preparing compiler from its "Preparing the compiler on the
remote computer" line. Its heading and the summary at the end say what it came to, with the commit,
version, sizes and counts only (never a motor value or table content): `installed v1.4.0 (<12 hex>) ·
FlightForge V · API N · N motors, M data files`, `up to date v1.4.0 (<12 hex>) · ... · data refreshed: ...`
(the build rows show as skipped), `skipped: GS26_FLIGHTFORGE=off`, `not updated: <reason>; kept v1.4.0
(<12 hex>)` (an earlier install stays in use), or `not installed: <reason>`. Without a release tag
(a commit or branch asked for) the commit stands alone. A section that failed says
"optional: the rest of the build is not affected"; the build still finishes and exits 0, and the
full reason is in the FlightForge log; a failed build adds its first error line to the summary and
to the block at the end (not to `INSTALL_STATUS.json`). The Install row says what went in and its size
and folder (`program 9.4 MB · motors (2) 18 kB · CEA data 41 MB in data/flightforge`), and the
summary gives each one's full path. Crate counts show on Compile only. Text too long for its row or heading goes on the lines below, wrapped
between words, never cut off (tested at 80 columns). Without the view (`./build.py docker`, no terminal) the same
result is printed as one `FlightForge: ...` line when it is done. With `--remote`, FlightForge's own
`ssh` reuses the login `build.py` made at the start, so it never asks for a password on the view's
screen. That login is shared with the station's remote builds running at the same time: ssh's
ControlMaster multiplexes each as a session of its own (a few at once, well below OpenSSH's default
`MaxSessions 10`).

CEA tables, motors and print files go only from the private checkout into the local `data/` folder,
which git and the Docker build ignore. They are never committed here, baked into an image or uploaded.

**On the Pi** (station checkout `~/GroundStation26`), the usual rebuild installs it too:

```sh
cd ~/GroundStation26 && git pull && ./build.py --remote USER@BUILD_HOST
```

Only FlightForge, without rebuilding the station: `./build.py flightforge --remote USER@BUILD_HOST`
(`./build.py flightforge` builds it on the Pi itself, slowly). Alone, it runs at normal priority. Skip it with `no_flightforge` or
`GS26_FLIGHTFORGE=off`.

**When it is not installed.** At the very end of the build, after the view's summary, a block says
so (red on a terminal) with the reason and a one-line fix, for example:

```text
FlightForge NOT installed: the private repository could not be fetched (no SSH access?).
  Fix: give this machine read access to University-at-Buffalo-SEDS/SEDS-FlightForge: ...
  The station uses its built-in model until FlightForge is installed.
  Log: ~/.cache/groundstation26/builds/runs/<run>/flightforge.log
```

When an earlier install is there and this attempt failed before installing (no release, no access,
a failed build), the block says it stays in use instead:

```text
FlightForge NOT updated: no FlightForge 1 release (no v1.x.y tag).
  Fix: publish a FlightForge release: a v1.x.y tag on University-at-Buffalo-SEDS/SEDS-FlightForge, ...
  The installed FlightForge v1.4.0 (bc0ad58470af) stays in use.
```

A skip that was asked for (`no_flightforge`, `GS26_FLIGHTFORGE=off`) is one line. Every attempt
writes `data/flightforge/INSTALL_STATUS.json` (`state`: installed, current, kept or failed;
`installed`; `reason`; `commit`; `tag`, the release tag or null; `kept`, the earlier install still in
use or null; `fix`; `time`), with no motor or table data, so it can be checked later:
`cat data/flightforge/INSTALL_STATUS.json`. With `GS26_FLIGHTFORGE=required` the build exits 1 when
FlightForge is not installed or not updated (after the station build, which is kept). The view's runs keep the full
FlightForge output: `~/.cache/groundstation26/builds/runs/*/flightforge.log` (the last 10 runs).

Why it may not be installed, and what to do:

| What the block says | What to do |
|---|---|
| no FlightForge 1 release (no v1.x.y tag) | a FlightForge release needs a `v1.x.y` tag; to test a branch on purpose, `flightforge_ref=dev` |
| its release tags could not be fetched | as for "the private repository could not be fetched" below; `git -C ~/Documents/Git/SEDS-FlightForge ls-remote --tags origin` must work |
| the private repository could not be fetched | `ssh -T git@github.com` as the user who runs `build.py` (not root: `sudo ./build.py` has no keys) must greet you without a prompt; a key with a passphrase needs `ssh-add` first; or use the deploy key below; or keep a clone that can `git fetch` at `~/Documents/Git/SEDS-FlightForge` |
| the local clone could not fetch it either | `git -C ~/Documents/Git/SEDS-FlightForge fetch origin` must work |
| its build failed | `./build.py flightforge --remote USER@BUILD_HOST` shows FlightForge's own output; HOST needs Docker and the user in its `docker` group |
| the built program does not name commit ... | build again; a remote build sends only committed files |
| no permission to write its data folder | `sudo chown -R $USER data/flightforge` |
| this looks like a container or image build | `build.py` on the station host itself; unset `GROUNDSTATION_NO_PARALLEL` there |

| Variable | Meaning |
|---|---|
| `GS26_FLIGHTFORGE_REPO` | Another SSH URL, e.g. a `~/.ssh/config` host alias for a deploy key |
| `GS26_FLIGHTFORGE_REF` | A tag, commit (hex) or branch to install instead of the newest release, for testing (also `flightforge_ref=REF`); anything else is refused |
| `GS26_FLIGHTFORGE_PRERELEASE` | `1`: pre-release tags (`v1.5.0-rc.1`) count when the newest release is chosen |
| `GS26_FLIGHTFORGE_CHECKOUT_DIR` | Use this FlightForge checkout as it is (no fetch) |
| `GS26_FLIGHTFORGE_INSTALL_DIR` | Install somewhere else than `data/flightforge` |
| `GS26_FLIGHTFORGE` | `off`: skip it; `required`: the build exits 1 when FlightForge is not installed |

**Access.** The machine that runs `build.py` needs SSH read access to SEDS-FlightForge. Check with
`ssh -T git@github.com` and `git ls-remote git@github.com:University-at-Buffalo-SEDS/SEDS-FlightForge.git`.
Without a team member's key on the Pi, use a read-only deploy key for that repository only:

```sh
ssh-keygen -t ed25519 -N "" -f ~/.ssh/flightforge_deploy -C "station pi flightforge read-only"
cat >> ~/.ssh/config <<'CFG'
Host github-flightforge
  HostName github.com
  User git
  IdentityFile ~/.ssh/flightforge_deploy
  IdentitiesOnly yes
CFG
export GS26_FLIGHTFORGE_REPO=git@github-flightforge:University-at-Buffalo-SEDS/SEDS-FlightForge.git
```

and have a repository admin add `~/.ssh/flightforge_deploy.pub` under SEDS-FlightForge > Settings >
Deploy keys, **without** write access. Put the `export` line in `~/.profile` so later builds use it.

### The FlightForge station API

`PROGRAM station --data DIR`, one JSON request on its input and one JSON answer line on its output
(FlightForge `docs/station-api.md`). Every request carries `{"api": "flightforge.station",
"version": 1, "op": ...}`; the station refuses an answer of another API or major version and says
which version it needs.

- `describe`: the program version and each motor of the data folder with its file identity (SHA-256
  over every file a run reads: `motor.json`, `case.yaml`, and the print file and CEA table the motor
  names), its grains (a motor's own grain is its `motor.json` `grain` name) and its `grain_default`
  (null when it names none). A changed print file or CEA table changes the identity, so the report
  flags `motor_setup_mismatch` and cached predictions are not reused.
- `predict_burn`: `{motor, grain, fill_kg, tank_c, supercharge_psig, ambient_pa}` gives the summary
  (impulse, burn time, peak thrust), the thrust, tank and chamber curves every 0.05 s, the liquid and
  vapour burn times, and the identity of the motor file it burned.

Each run has the timeout above, is killed when cancelled (the live prediction cancels a run when newer
conditions arrive), and its answer is read up to 8 MiB. When the program exits but a process it started
keeps its output open, the answer is waited for at most the rest of the timeout (at least 2 s) and then
that process group is killed. Errors name the program by its file name and never quote a motor file:
FlightForge's refusals of the request (`bad_request`, `unsupported_version`, `unknown_motor`,
`unknown_grain`, `no_grain`, `input`) are passed on as one line without the data folder's path
("FlightForge refused (input): oxidizer_mass_kg must be from 1 to 50, not 0.5."); any other refusal
(`motor_unreadable`, `model`, `unfinished`), whose reason may quote the motor's option values, is
named by its code only.

## Grain

The **Motor grain** setting (`motor_grain`) lists the grains the provider's motor file defines: the
built-in model's `hybrid_motor.json` `grains`, or the FlightForge motor's grains, each by its plain
label when FlightForge names one (`grains[].label`, e.g. "Star"), else by its name; the motor file's
default is marked "(default)" and is the setting's `default`. With FlightForge, the **FlightForge
motor** setting (`flightforge_motor`) chooses the motor folder first.

## Motor

With FlightForge, a prediction uses, in order:

1. the FlightForge motor setting, when it is set: a set value always wins;
2. the station's default motor for the station mode's purpose (below);
3. the only usable motor, when there is exactly one.

Otherwise it is refused: "Choose the FlightForge motor in Settings > Ground Station > Motor prediction
(FlightForge has A, B). No station default is set for static fire." A set value or a default that names
a motor that is missing or does not open refuses with the reason; it never falls back to another
motor. The built-in model has one motor file and ignores the defaults.

**Purpose.** The station mode decides what the motor is for:

| Station mode | Purpose (`setup.purpose`) |
|---|---|
| `test_fire`, `integrated_ground_test` | `static_fire` (the motor burns on the stand) |
| `normal`, `hitl`, `testing` | `flight` |

**Defaults.** The default motor of each purpose is private data, so it is not in this repository: it
is the file `station_motor_defaults.json` in FlightForge's data folder (`SEDS_FLIGHTFORGE_DATA_DIR`,
by default `data/flightforge/station_motor_defaults.json`, beside `motors/`):

```json
{"static_fire": "STAND_MOTOR_FOLDER", "flight": "FLIGHT_MOTOR_FOLDER"}
```

Each value is a folder name under `motors/`; either key may be left out (no default for that purpose).
The file is placed by hand on the station; the FlightForge installer never writes or removes it. It is
read with each provider check (at most every 30 s), so a change needs no restart. An unknown key or a
file that is not valid JSON is not used: with several motors the prediction is refused and the
refusal names the file's problem (also `provider.motor_defaults.problem`).

`setup` says which motor is in use now and why: `motor_source` is `setting`, `station_default` or
`only_motor`, and `motor_reason` says it for the operator: "set by NAME" (who last set it here),
"default for static fire" / "default for flight", or "the only motor".

A prediction uses, in order:

1. the grain an archived fire record names (a saved fire is rerun with what it burned);
2. the Motor grain setting;
3. the motor file's own default (`fire_grain_default` in `hybrid_motor.json`, `grain_default` in a
   FlightForge `motor.json`, or a FlightForge motor's only grain).

The default lives only in the motor file. The team's motor is star: `fire_grain_default` is the star
grain in the private `hybrid_motor.json` (since 2026-12-16; it was the cylindrical grain of the
2026-11-16 fire), written there from the motor file with its size (`tools/flight_profile/motor_spec.py`),
and the FlightForge static-fire motor's one grain is its star. Nothing in this
repository names a default grain. The 2026-11-16 seed fire names its grain (`cylindrical_preset`)
in its record, so it is still rerun and fitted with what it burned; a station whose archive holds
the seed without a grain gets it at start.

Each must be a grain the motor file defines. With none of them the prediction is **refused**: "No
grain: the motor file hybrid_motor.json has no grain default and the Motor grain setting is not set.
Choose one of ... in Settings > Ground Station > Motor prediction." There is no built-in default grain
any more (the earlier fallback to `cylindrical_preset` is gone). The model fit picks a fire's grain the
same way (`hybrid_fit::record_grain`): a record grain the motor file does not define, or no grain and
no default, leaves the fire out with the reason instead of fitting it with another grain.

## Stamps and the mismatch flag

- Every prediction (`Predicted`) carries `provider`, `provider_label`, `motor_file: {name, sha256, sha256_short}`,
  `grain` and `grain_source` (`record`, `setting` or `motor_file_default`).
- Every capture's `details.motor_setup` holds the setup at its start: `{provider, provider_label,
  motor: {name, sha256, sha256_short}, grain, grain_label, grain_source, purpose, motor_source,
  motor_reason, refusal}` (from the last provider check and the saved
  settings; it never runs FlightForge).
- A burn report carries `motor_setup` (the capture's stamp, or the setup when it was computed) and
  `predicted_unavailable` (why there is no prediction). Saved, live and review reports, a custom window's
  included, take both from the recording, never from the station now (`motor_provider::review_purpose`,
  `review_setup`):
  - the **purpose** (the default motor the prediction resolves, `setup.purpose`) is the one of the
    recording's station mode (its `GS_STATION_MODE` row, else the capture manifest's `station_mode`;
    a saved report's `mode`), else the stamp's `purpose`;
  - `motor_setup` is the capture's stamp.

  Fallback for recordings from before stamps or recorded modes: no stamp gives the setup the station
  uses now for the recording's purpose (so `motor_setup_mismatch` cannot fire); neither a recorded mode
  nor a stamp with a purpose gives the station mode in force now (the behaviour before).
- When the prediction used another provider,
  motor file, motor file version or grain than the stamp, the report has the warning flag
  `motor_setup_mismatch` with both values, e.g. "The prediction does not use the motor setup of the
  capture: grain star at the capture, round for the prediction."

Wherever a motor file is served (`{name, sha256, sha256_short}`), `sha256_short` is the first 12
characters of `sha256` for display (null when there is no hash); the full hash identifies the version.

## API

### `GET /api/station/simulator` (public, read-only)

Two answers in one: the app's **one sidebar entry**, and who predicts the burns.

```json
{"provider": "station", "label": "FlightForge", "title": "Simulator · FlightForge",
 "inactive_reason": "The Simulator page's runs fly FlightForge's motor model. This station does not serve FlightForge's own pages (its worker API) yet.",
 "program_version": "0.1.0", "api_version": 1, "capabilities": ["predict_burn", "simulator_runs"],
 "model": {"provider": "flightforge", "label": "FlightForge 0.1.0", "program_version": "0.1.0",
           "program_commit": "0123456789ab", "program_release": "v1.4.0", "api_version": 1, "reason": null},
 "motor_provider": {"provider": "flightforge", "label": "FlightForge 0.1.0",
                    "reason": "FlightForge predicts the burns of the burn report, the live motor prediction, the saved-fire reruns and the Simulator page's runs.",
                    "program_version": "0.1.0", "program_commit": "0123456789ab", "program_release": "v1.4.0",
                    "api_version": 1}}
```

- `provider` is the sidebar entry: `flightforge` only when the station serves FlightForge's own pages,
  i.e. `capabilities` lists `worker_rpc` (the FlightForge worker protocol the app's FlightForge page
  uses: `system.describe`, `runs.*`, `settings.*`). This station does not serve it yet, so `provider`
  is `station` (the built-in Simulator) even with FlightForge installed. The app never shows both.
  `inactive_reason` says why the other entry is not shown; `label` is the entry's name: "FlightForge"
  when FlightForge's burn runs the Simulator page, "Simulator" otherwise (one entry, never both);
  `title` is the page's title ("Simulator · FlightForge", else "Simulator").
- `model` is that model: `provider`, `label`, `program_version`, `program_commit` (FlightForge's
  `program.commit`, else the installer's `INSTALLED.json` commit, else null), `program_release` (the
  release tag the installer recorded, e.g. `v1.4.0`; null for a commit or branch asked for or the
  built-in model), `api_version`, and
  `reason`: null with FlightForge and when FlightForge is not installed; with an installed FlightForge
  that cannot be used, why, said once ("FlightForge is installed but not usable: .... The Simulator
  runs the built-in model."). The app shows it on the Simulator page only, never as an alert.
- `capabilities` lists what the station does with FlightForge (`predict_burn` when it predicts the
  burns, `simulator_runs` when the Simulator page's runs fly its burn).
- `motor_provider` is who predicts the burns: `provider` `flightforge` or `built-in`, its `label`, and
  `reason` (with FlightForge: what it predicts; with the built-in model: why an installed FlightForge
  is not used, or null when FlightForge is not installed). The top-level `inactive_reason` is null for
  the built-in Simulator.

### `GET /api/station/motor-prediction` (ViewData)

```json
{"version": 1, "revision": 2,
 "provider": {"id": "built-in", "label": "Built-in model",
              "inactive_reason": null,
              "program_version": null, "api_version": null, "unavailable": null,
              "motor_defaults": null},
 "settings": [
   {"id": "motor_grain", "label": "Motor grain", "section": "mission", "group": "Motor prediction",
    "type": "select",
    "options": [{"value": "example_star", "label": "Star", "is_default": false,
                 "disabled": false, "reason": null},
                {"value": "example_round", "label": "Round (default)", "is_default": true,
                 "disabled": false, "reason": null}],
    "value": "example_star", "default": "example_round", "configured": true, "help": "...",
    "edit_permission": "send_commands", "editable": true, "edit_reason": null,
    "updated_at_ms": 1767225600000, "updated_by": "operator"}],
 "setup": {"provider": "built-in", "provider_label": "Built-in model",
           "motor": {"name": "hybrid_motor.json", "sha256": "...", "sha256_short": "...",
                     "derived_from": {"name": "ExampleMotor", "sha256": "...", "sha256_short": "..."}},
           "grain": "example_star", "grain_label": "Star", "grain_source": "setting",
           "purpose": "flight", "motor_source": "only_motor", "motor_reason": "the only motor",
           "refusal": null}}
```

The built-in model's `motor` has `derived_from` when its `hybrid_motor.json` was written from a
motor file (`motor_file`, [motor-data.md](motor-data.md) "From the motor file"): that motor's name
and FlightForge identity. Its motor values and default grain come from there.

- `settings` is a generic list: the app renders each entry by its `type` (`select`: the `options`,
  disabled ones with their `reason`). A grain option's `value` is its id, the value that is stored
  and sent back in `PUT`; `label` is the plain name the motor file gives it (`label` of a grain in
  `hybrid_motor.json`, `grain_label` or a grain's `label` in a FlightForge `motor.json`), or the id
  when the file gives none, with " (default)" on the default. `is_default` marks the option that
  applies while the setting is unset (at most one): the motor file's grain default, or for
  `flightforge_motor` the station's default motor for the purpose. The app shows `label` and maps
  `setup.grain` to it. `flightforge_motor` is listed only with FlightForge, before
  `motor_grain`.
- `default` is what is used while `value` is null: for `flightforge_motor` the station's default motor
  for the station mode's purpose (its option's label ends "default for static fire"), for
  `motor_grain` the grain default of the motor in use. `configured` is true only for a set value.
- `editable` is true for an account with command permission (an administrator always has it); when
  false, `edit_reason` says why ("Changing it needs command permission (send_commands); this account
  has view access only.", or "Sign in ..." for a request without a session). The station reads the
  session from the `Authorization: Bearer TOKEN` header only (there is no session cookie): a request
  without it is the anonymous viewer and gets `editable: false`.
- `provider.motor_defaults` (FlightForge only, else null) is `{static_fire, flight, problem}` as read
  from `station_motor_defaults.json`.
- `setup` is what a prediction uses now, or `refusal` says why there is none. The pre-fire checklist
  shows `setup.grain` read-only.

### `PUT /api/station/motor-prediction` (SendCommands)

`{"expected_revision": 2, "values": {"motor_grain": "example_star", "flightforge_motor": null}}`;
`null` clears a setting. A value must be one of the options offered now (422 otherwise, with the
list), 400 for an unknown id, 403 without command permission, 409 when the revision is stale (with
`current`). The reply is the list as `GET` returns it. Each change is a station message and an audit
entry in `motor_prediction_settings.json` beside the station database.
