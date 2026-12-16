# Build progress

`build.py` shows what each build is doing while it runs: one block for the
frontend and one for the backend, with every step, where it runs (`local` on this
computer, `remote` on the build machine; its address is not shown), how long it
took, and what the running step has done so far. It works the same for a local
build and with `--remote HOST`. Nothing has to be installed for it.

| Shown | Where it comes from |
| --- | --- |
| Steps and times | build.py and its helpers report each step when it starts |
| `267/268 crates` (backend) | cargo's JSON messages. The total is the number of packages `cargo tree` lists for the same target and features. If that list is not available, only the number done is shown |
| `40 of about 500 crates` (frontend) | dx's own count, read from its log lines. dx guesses the total on a stable toolchain, hence "about" |
| `compiling groundstation_backend, 4:12 (last time 6:30)` | cargo's "Compiling" line, and the saved time of the last build of that kind on that host |
| Percent, size, speed and time left of a copy | rsync. A dry run first finds how much must really be copied |
| `Remote build machine answers, load 9.1` | a line that the build machine itself sends every 3 s over the build's connection |
| `about 6 min left (estimate)` | the step times of the last successful build of the same kind on the same host. Not shown without one, or once a step takes longer than it did then |

**A slow step or a dead connection?** While the build machine answers, the mark beside the
running step moves. After 10 s without an answer the first line says `No answer
from the remote build machine`, the mark becomes a still `!`, and the build goes on waiting as
before: ssh gives up after about 90 s without an answer, and then the build
fails with `The connection to the remote build machine was lost`. Starting the same command again
goes on from what HOST has already compiled.

## Keys

| Key | |
| --- | --- |
| `l` | the log of the first build, then of the next, then back |
| `v` | the last output lines below the steps |
| `q` or Ctrl+C | stop; asks first. `y` or Ctrl+C again stops both builds and the containers on HOST, any other key goes on |

## At the end

On success: the versions, times and sizes, what was installed where, and, when
the backend was built, that **a restart is still needed**: a running station
keeps the old program. On failure: the failed step, the error output and the
path of the full log. If one build fails, the other one still finishes first.

**The summary stays until Enter** when something in it is worth reading: a failed build (any
part), `FlightForge NOT installed` or `FlightForge NOT updated` (not when it was skipped on purpose with `no_flightforge` or
`GS26_FLIGHTFORGE=off`) or `RESTART STILL NEEDED`. build.py then asks `... press Enter to close`
below the summary and exits with the same code once Enter is pressed (non-zero after a failure,
0 after a warning). A build with nothing to read, and argument errors, exit at once as before. It
never waits without a terminal on both standard input and output, with `--yes` (`-y`) or
`--non-interactive`, with `CI` set (anything but `0`/`false`) or with `GS26_BUILD_NO_WAIT=1`:
automation gets the same summary and exit code immediately (`scripts/build_end.py`).

## Plain output

Without a terminal (CI, a pipe, systemd), with `--plain`, with `NO_COLOR` set or
with `TERM=dumb`, the tools' output is printed line by line, with a line when a
step starts or ends and a status line for each running build every 30 s. Both
streams of the builds go to standard output. Ctrl+C stops at once.

While the live view is open, git and ssh cannot ask for a password on the
terminal and fail instead. The login to HOST happens before the view opens. If
something else must ask, use `--plain`. After that one login, every ssh of the
build, also with `--plain` and in the processes it starts (the frontend, backend
and FlightForge builds, FlightForge's own `build.py --remote`), reuses its shared
connection or fails at once with `BatchMode=yes` (`GS_REMOTE_BUILD_LOGGED_IN`):
never a password prompt in the middle of a build. A password given in
`--remote user:password@host` is still passed through `SSH_ASKPASS`. No step of
the build runs `sudo`.

FlightForge is a third section with the same rows as the backend's (see
[motor-provider.md](motor-provider.md), "Installing FlightForge").

## Logs

The full output of every build is in
`~/.cache/groundstation26/builds/runs/DATE-TIME-PID/` (`~/Library/Caches/GroundStation26/builds`
on macOS, or `$GS26_BUILD_CACHE_DIR`): `frontend.log`, `backend.log` and the
progress events in `events.jsonl`. The last 10 runs are kept. `times.json` beside
`runs` holds the times for the estimates. The password of
`--remote user:password@host` is removed from all of these and from the view. It
is still visible in the list of processes as part of the command that was typed,
so an SSH key is better.

`log=FILE` still writes one combined log as before.

## Using the view in another build script

`scripts/buildview/` knows nothing about this project and can be copied as it
is; `scripts/station_view.py` is the part that names the station's steps.

```python
from buildview import Build, Step, events, open_session, tools

with open_session("App build", [Build("app", "App", [Step("compile", "Compile", "local")])],
                  cache=cache_folder) as session, session.build("app"):
    events.step("compile")
    tools.CargoProgress("app").run(["cargo", "build"], ["cargo", "tree"], folder)
```

`session.build(name)` sends all output of this process and its children to that
build's log. For parallel builds, give `session.task(name, function)` to a
`multiprocessing.Process` and wait with `session.wait(name=process)`. Code in
any child process reports with `events`; without a view those calls do nothing.
On Windows there is no view and the build runs as before.
