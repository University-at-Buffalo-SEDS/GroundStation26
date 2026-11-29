#!/usr/bin/env python3
import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

CARGO = ["cargo", "run", "--release", "-p", "map_downloader"]
PLAN_MARKER = "MAP_PLAN_JSON "
# Includes building map_downloader on a fresh checkout.
PLAN_TIMEOUT_S = 600


def run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> None:
    """Runs one downloader. Ctrl-C reaches the downloader too (same terminal
    process group); it stops admitting tiles, commits what is in flight and
    exits, so this waits for it instead of killing it mid-batch."""
    print(f"Running: {' '.join(cmd)} (cwd={cwd})")
    process = subprocess.Popen(cmd, cwd=cwd, env=env)
    while True:
        try:
            code = process.wait()
            break
        except KeyboardInterrupt:
            print("\nWaiting for the downloader to commit and stop (Ctrl-C again inside it quits at once)...",
                  file=sys.stderr)
    if code != 0:
        raise subprocess.CalledProcessError(code, cmd)


def phase_name(binary_args: list[str]) -> str:
    if "--terrain" in binary_args:
        return "terrain"
    if "--buildings" in binary_args:
        return "buildings"
    return "imagery"


def fetch_plan(repo_root: Path, env: dict[str, str]) -> dict | None:
    """Every phase's planned and pending units from `map_downloader --plan`
    (no network, no writes); None if it cannot be read."""
    print("Scanning existing map data for the overall progress (map_downloader --plan) ...", flush=True)
    try:
        # Progress lines go to stderr (the terminal); only the result line is read.
        result = subprocess.run(CARGO + ["--", "--plan"], cwd=repo_root, env=env, check=True,
                                stdout=subprocess.PIPE, text=True, timeout=PLAN_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        print(f"Planning took over {PLAN_TIMEOUT_S} s; downloading without the combined overall view "
              "(each phase still shows its own totals).", flush=True)
        return None
    except (OSError, subprocess.CalledProcessError):
        print("Planning failed; downloading without the combined overall view.", flush=True)
        return None
    return parse_plan(result.stdout)


def parse_plan(stdout: str) -> dict | None:
    for line in stdout.splitlines():
        if line.startswith(PLAN_MARKER):
            try:
                plan = json.loads(line[len(PLAN_MARKER):])
            except json.JSONDecodeError:
                return None
            return plan if isinstance(plan, dict) else None
    return None


def progress_plan(plan: dict, names: list[str], index: int, measured: dict[str, float]) -> str:
    """MAP_PROGRESS_PLAN for run `index`: every phase of this run with its
    planned/pending units, plus the seconds per unit measured for phases that
    already finished, so one overall bar and ETA covers the whole run."""
    phases = []
    for name in names:
        entry = plan.get(name, {})
        phases.append({
            "name": name,
            "unit": entry.get("unit", "tiles"),
            "planned": int(entry.get("planned", 0)),
            "pending": int(entry.get("pending", 0)),
            "seconds_per_unit": measured.get(name),
        })
    return json.dumps({"index": index, "phases": phases}, separators=(",", ":"))


def describe_plan(plan: dict, names: list[str]) -> str:
    parts = []
    for name in names:
        entry = plan.get(name, {})
        planned, pending = int(entry.get("planned", 0)), int(entry.get("pending", 0))
        parts.append(f"{name} {planned:,} {entry.get('unit', 'tiles')} ({planned - pending:,} already saved)")
    total = sum(int(plan.get(n, {}).get("planned", 0)) for n in names)
    done = sum(int(plan.get(n, {}).get("planned", 0)) - int(plan.get(n, {}).get("pending", 0)) for n in names)
    return f"Overall plan: {'; '.join(parts)}; {done:,}/{total:,} done"


# High-detail regions the downloader can add (map_downloader/src/profile.rs
# SELECTABLE_REGIONS). Rough storage for zoom 9-17 satellite JPEG tiles at
# about 25-40 KB each; actual size depends on the imagery.
REGIONS = [
    ("urrg", "URRG launch field (Potter, NY)", 12_474, (300, 490)),
    ("ub", "UB campus (Buffalo, NY)", 7_246, (180, 280)),
    ("midland", "Midland, TX (city, airport, launch site)", 12_807, (320, 510)),
]


def parse_regions(value: str) -> list[str]:
    known = {name for name, *_ in REGIONS}
    picked = []
    for name in (part.strip().lower() for part in value.split(",")):
        if not name:
            continue
        if name not in known:
            raise ValueError(f"unknown region {name!r}; choose from {', '.join(sorted(known))}")
        if name not in picked:
            picked.append(name)
    if not picked:
        raise ValueError("choose at least one region")
    return picked


def describe(names: list[str]) -> str:
    low = sum(size[0] for name, _, _, size in REGIONS if name in names)
    high = sum(size[1] for name, _, _, size in REGIONS if name in names)
    return f"~{low}-{high} MB"


def pick_regions_tui() -> list[str]:
    """Checkbox picker: arrows/j/k move, space toggles, a toggles all, enter confirms."""
    import curses

    def run_picker(screen) -> list[str]:
        curses.curs_set(0)
        chosen = [False] * len(REGIONS)
        at = 0
        message = ""
        while True:
            screen.erase()
            screen.addstr(0, 0, "High-detail map regions (zoom 9-17). Select one or more:")
            for index, (name, label, tiles, (low, high)) in enumerate(REGIONS):
                mark = "[x]" if chosen[index] else "[ ]"
                line = f" {mark} {label:<34} {tiles:>6} tiles  ~{low}-{high} MB"
                screen.addstr(2 + index, 0, line, curses.A_REVERSE if index == at else curses.A_NORMAL)
            selected = [REGIONS[i][0] for i, on in enumerate(chosen) if on]
            total = describe(selected) if selected else "nothing selected"
            screen.addstr(3 + len(REGIONS), 0, f"Total: {total}")
            screen.addstr(5 + len(REGIONS), 0, "space: toggle  a: all  enter: download  q: cancel")
            if message:
                screen.addstr(7 + len(REGIONS), 0, message)
            key = screen.getch()
            if key in (curses.KEY_UP, ord("k")):
                at = (at - 1) % len(REGIONS)
            elif key in (curses.KEY_DOWN, ord("j")):
                at = (at + 1) % len(REGIONS)
            elif key == ord(" "):
                chosen[at] = not chosen[at]
            elif key == ord("a"):
                chosen = [not all(chosen)] * len(REGIONS)
            elif key in (curses.KEY_ENTER, 10, 13):
                if selected:
                    return selected
                message = "Select at least one region (space)."
            elif key in (ord("q"), 27):
                raise KeyboardInterrupt

    return curses.wrapper(run_picker)


def pick_regions_text() -> list[str]:
    print("High-detail map regions (zoom 9-17):")
    for name, label, tiles, (low, high) in REGIONS:
        print(f"  {name:<8} {label:<34} {tiles:>6} tiles  ~{low}-{high} MB")
    while True:
        try:
            return parse_regions(input("Regions to download (comma separated, e.g. urrg,ub): "))
        except ValueError as error:
            print(f"  {error}")


def choose_regions(args: argparse.Namespace) -> list[str] | None:
    """--regions wins; otherwise ask on a terminal. None keeps the defaults."""
    if args.regions is not None:
        return parse_regions(args.regions)
    if args.test or args.repair_tile or not sys.stdin.isatty():
        return None
    try:
        return pick_regions_tui()
    except Exception:
        # No curses (or a terminal too small to draw): ask in plain text.
        return pick_regions_text()


def legacy_leftovers(repo_root: Path, env: dict[str, str]) -> list[Path]:
    """Tile directories and half-built bundles older installs left beside the
    bundles of the region this run writes."""
    region = env.get("MAP_REGION") or ("rrls" if env.get("MAP_PROFILE") == "rrls" else "north_america")
    base = repo_root / "backend" / "data" / "maps" / region
    found = [base / name for name in ("tiles", "terrain") if (base / name).is_dir()]
    found += [base / name for name in ("tiles.sqlite.tmp", "tiles.sqlite3.tmp", "terrain.sqlite.tmp", "terrain.sqlite3.tmp")
              if (base / name).is_file()]
    return found


def confirm_migration(found: list[Path]) -> bool:
    print("Older map data found beside the bundles:")
    for path in found:
        print(f"  {path}")
    try:
        answer = input("Import it into the bundles and remove the leftovers after verification? [y/N] ")
    except EOFError:
        return False
    return answer.strip().lower() in ("y", "yes")


def downloader_runs(args: argparse.Namespace) -> list[list[str]]:
    """The map_downloader invocations: imagery, then the terrain (DEM), then the
    OpenStreetMap buildings for the same high-detail regions. Repairs touch the
    imagery only."""
    if args.repair_tile:
        return [[arg for tile in args.repair_tile for arg in ("--repair-tile", tile)]]
    base = ["--test"] if args.test else []
    bundle_possible = (not args.no_bundle and not args.via_tiles) or args.test
    only = args.terrain_only or args.buildings_only
    if only and not bundle_possible:
        raise SystemExit("Error: terrain and buildings download only into their bundles; remove --no-bundle/--via-tiles.")
    runs = []
    if not only:
        runs.append(base)
    if (args.terrain_only or (not only and not args.no_terrain)) and bundle_possible:
        runs.append(base + ["--terrain"])
    if (args.buildings_only or (not only and not args.no_buildings)) and bundle_possible:
        runs.append(base + ["--buildings"])
    return runs


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Download offline map tiles.")
    parser.add_argument("--profile", choices=["groundstation", "rrls"], default=None,
                        help="Coverage preset: rrls downloads only UB, URRG and Midland into its own bounded dataset; default keeps normal GroundStation coverage.")
    parser.add_argument("--regions", default=None, metavar="urrg,ub,midland",
                        help="High-detail regions to download, one or more of urrg, ub, midland. "
                             "Without it an interactive picker asks (on a terminal).")
    parser.add_argument("--repair-tile", action="append", default=[], metavar="Z/X/Y",
                        help="Refetch only selected cached coordinates (repeat up to32); preserves each old tile until a valid replacement commits. Cannot combine with --test.")
    parser.add_argument("--test",action="store_true",help="Test a few configured map tiles without creating or writing map data; reports direct and fallback routing.")
    parser.add_argument(
        "--max-concurrent",
        type=int,
        default=None,
        help="Set MAP_MAX_CONCURRENT (e.g. 64, 128, 256).",
    )
    parser.add_argument(
        "--max-bandwidth-mibps",
        type=float,
        default=None,
        help="Set MAP_MAX_BANDWIDTH_MIBPS (MiB/s). <=0 disables cap.",
    )
    parser.add_argument(
        "--no-bundle",
        action="store_true",
        help="Disable automatic generation of backend/data/maps/<region>/tiles.sqlite3.",
    )
    parser.add_argument(
        "--bundle-path",
        type=Path,
        default=None,
        help="Set MAP_BUNDLE_PATH output path for generated tile sqlite bundle.",
    )
    parser.add_argument(
        "--no-bundle-resume",
        action="store_true",
        help="Disable incremental/resumable bundle updates and rebuild bundle DB from scratch.",
    )
    parser.add_argument(
        "--keep-tiles",
        action="store_true",
        help="Keep backend/data/maps/<region>/tiles after successful bundle build (default removes tiles and keeps "
             "DB).",
    )
    parser.add_argument(
        "--direct-to-db",
        action="store_true",
        help="Download tiles directly into the bundle DB (default behavior).",
    )
    parser.add_argument(
        "--via-tiles",
        action="store_true",
        help="Use legacy flow: download into tiles directory before bundling.",
    )
    parser.add_argument(
        "--direct-interface", nargs="?", const="auto", default=None, metavar="auto|NAME",
        help="Bind every downloader socket (imagery, terrain, buildings) to this interface (auto if omitted), bypassing VPN/proxy, "
             "with no fallback to the normal network unless --direct-fallback. Concurrency defaults to 64 here. "
             "Does not change any network configuration.",
    )
    parser.add_argument(
        "--direct-fallback", action="store_true",
        help="With --direct-interface: if that interface keeps failing, let downloads use the normal network (VPN) "
             "temporarily. Default: only the chosen interface is used; failures pause and retry it.",
    )
    parser.add_argument(
        "--no-terrain", action="store_true",
        help="Skip the terrain (DEM) download that follows the imagery (backend/data/maps/<region>/terrain.sqlite3).",
    )
    parser.add_argument(
        "--terrain-only", action="store_true",
        help="Download only the terrain (DEM) for the selected regions, not the imagery.",
    )
    parser.add_argument(
        "--terrain-max-zoom", type=int, default=None, metavar="Z",
        help="Deepest DEM zoom (MAP_TERRAIN_MAX_ZOOM, default 12, at most 15).",
    )
    parser.add_argument(
        "--no-buildings", action="store_true",
        help="Skip the OpenStreetMap 3D buildings download for the high-detail regions (backend/data/maps/<region>/buildings.sqlite3).",
    )
    parser.add_argument(
        "--buildings-only", action="store_true",
        help="Download only the OpenStreetMap 3D buildings for the selected high-detail regions.",
    )
    parser.add_argument(
        "--keep-outside", action="store_true",
        help="Keep saved tiles/buildings outside the coverage plan. By default a run that completes removes them "
             "from that layer's database (the default regions are always kept).",
    )
    parser.add_argument(
        "--prune", action="store_true",
        help="Prune to this run's selection (--regions, zoom limits) instead of the default coverage, "
             "e.g. --regions urrg --prune keeps only URRG detail.",
    )
    parser.add_argument(
        "--refresh-older-than", type=float, default=None, metavar="DAYS",
        help="Refetch and replace in place saved tiles and buildings chunks fetched more than DAYS ago "
             "(tiles from older downloaders count as older).",
    )
    parser.add_argument(
        "--compact", action="store_true",
        help="Shrink older bundles (made before incremental vacuum) by rewriting them after pruning. "
             "Stop the station first; needs free space for a copy of the live data.",
    )
    parser.add_argument(
        "--migrate-legacy", action="store_true",
        help="Import leftover tile directories (via-tiles) and half-built bundles into the bundles, removing each "
             "leftover once its tiles are verified in the bundle. Asked interactively when found on a terminal.",
    )
    parser.add_argument(
        "--min-free-mib", type=int, default=None,
        help="Keep at least this much disk space free during bundle download (default: 2048 MiB).",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    if args.test and args.repair_tile:
        print("Error: --test and --repair-tile cannot be combined; --test never writes map data.", file=sys.stderr)
        sys.exit(2)
    repo_root = Path(__file__).resolve().parent
    env = os.environ.copy()
    if args.profile is not None:
        env["MAP_PROFILE"] = args.profile
    try:
        regions = choose_regions(args)
    except ValueError as error:
        print(f"Error: --regions: {error}", file=sys.stderr)
        sys.exit(2)
    if regions is not None:
        env["MAP_REGIONS"] = ",".join(regions)
        print(f"High-detail regions: {', '.join(regions)} ({describe(regions)})")
    if args.direct_to_db and args.via_tiles:
        print("Error: --direct-to-db and --via-tiles are mutually exclusive.", file=sys.stderr)
        sys.exit(2)
    if args.direct_to_db and args.no_bundle:
        print("Error: --direct-to-db requires bundle generation (remove --no-bundle).", file=sys.stderr)
        sys.exit(2)

    if args.direct_fallback and args.direct_interface is None:
        print("Error: --direct-fallback needs --direct-interface.", file=sys.stderr)
        sys.exit(2)
    if args.direct_interface is not None:
        env["MAP_DIRECT_INTERFACE"] = args.direct_interface
        print(f"Direct map interface requested: {args.direct_interface}"
              + (" (normal-network fallback allowed)" if args.direct_fallback else " (no fallback to the normal network)"))
    if args.direct_fallback:
        env["MAP_DIRECT_FALLBACK"] = "1"

    if args.min_free_mib is not None:
        if args.min_free_mib < 0:
            print("Error: --min-free-mib must be nonnegative.", file=sys.stderr)
            sys.exit(2)
        env["MAP_MIN_FREE_MIB"] = str(args.min_free_mib)

    if args.max_concurrent is not None:
        env["MAP_MAX_CONCURRENT"] = str(args.max_concurrent)
        print(f"Using MAP_MAX_CONCURRENT={env['MAP_MAX_CONCURRENT']}")
    if args.max_bandwidth_mibps is not None:
        env["MAP_MAX_BANDWIDTH_MIBPS"] = str(args.max_bandwidth_mibps)
        print(f"Using MAP_MAX_BANDWIDTH_MIBPS={env['MAP_MAX_BANDWIDTH_MIBPS']}")
    if args.no_bundle:
        env["MAP_BUILD_BUNDLE"] = "0"
        env["MAP_DIRECT_TO_BUNDLE"] = "0"
        print("Using MAP_BUILD_BUNDLE=0")
    if args.bundle_path is not None:
        env["MAP_BUNDLE_PATH"] = str(args.bundle_path)
        print(f"Using MAP_BUNDLE_PATH={env['MAP_BUNDLE_PATH']}")
    if args.no_bundle_resume:
        env["MAP_BUNDLE_RESUME"] = "0"
        print("Using MAP_BUNDLE_RESUME=0")
    if args.keep_tiles:
        env["MAP_KEEP_TILES"] = "1"
        print("Using MAP_KEEP_TILES=1")
    if args.direct_to_db:
        env["MAP_DIRECT_TO_BUNDLE"] = "1"
        print("Using MAP_DIRECT_TO_BUNDLE=1")
    if args.via_tiles:
        env["MAP_DIRECT_TO_BUNDLE"] = "0"
        print("Using MAP_DIRECT_TO_BUNDLE=0")

    if args.keep_outside and args.prune:
        print("Error: --keep-outside and --prune are mutually exclusive.", file=sys.stderr)
        sys.exit(2)
    if args.keep_outside:
        env["MAP_PRUNE"] = "off"
    elif args.prune:
        env["MAP_PRUNE"] = "selected"
    if args.refresh_older_than is not None:
        if args.refresh_older_than < 0:
            print("Error: --refresh-older-than must be nonnegative.", file=sys.stderr)
            sys.exit(2)
        env["MAP_REFRESH_OLDER_THAN_DAYS"] = str(args.refresh_older_than)
    if args.compact:
        env["MAP_COMPACT"] = "1"

    if args.no_terrain and args.terrain_only:
        print("Error: --no-terrain and --terrain-only are mutually exclusive.", file=sys.stderr)
        sys.exit(2)
    if args.no_buildings and args.buildings_only:
        print("Error: --no-buildings and --buildings-only are mutually exclusive.", file=sys.stderr)
        sys.exit(2)
    if args.terrain_only and args.buildings_only:
        print("Error: --terrain-only and --buildings-only are mutually exclusive.", file=sys.stderr)
        sys.exit(2)
    if args.terrain_max_zoom is not None:
        if not 0 <= args.terrain_max_zoom <= 15:
            print("Error: --terrain-max-zoom must be 0..15.", file=sys.stderr)
            sys.exit(2)
        env["MAP_TERRAIN_MAX_ZOOM"] = str(args.terrain_max_zoom)

    if args.migrate_legacy:
        if args.via_tiles or args.no_bundle:
            print("Error: --migrate-legacy moves tile directories into the bundles; remove --via-tiles/--no-bundle.",
                  file=sys.stderr)
            sys.exit(2)
        env["MAP_MIGRATE_LEGACY"] = "1"
    elif (sys.stdin.isatty() and not args.test and not args.repair_tile and not args.via_tiles
          and not args.no_bundle):
        found = legacy_leftovers(repo_root, env)
        if found and confirm_migration(found):
            env["MAP_MIGRATE_LEGACY"] = "1"

    runs = downloader_runs(args)
    names = [phase_name(binary_args) for binary_args in runs]
    plan = None
    if len(runs) > 1 and not args.test and not args.repair_tile:
        plan = fetch_plan(repo_root, env)
        if plan is not None:
            print(describe_plan(plan, names))
    measured: dict[str, float] = {}
    try:
        for index, binary_args in enumerate(runs):
            run_env = env
            if plan is not None:
                run_env = dict(env)
                run_env["MAP_PROGRESS_PLAN"] = progress_plan(plan, names, index, measured)
            started = time.monotonic()
            run(
                CARGO + (["--"] + binary_args if binary_args else []),
                cwd=repo_root,
                env=run_env,
            )
            pending = int((plan or {}).get(names[index], {}).get("pending", 0))
            if pending > 0:
                measured[names[index]] = (time.monotonic() - started) / pending
    except subprocess.CalledProcessError as e:
        if e.returncode == 130:
            print("Map download stopped; committed data is kept. Run again to resume.", file=sys.stderr)
        else:
            print("Map downloader exited with error.", file=sys.stderr)
        sys.exit(e.returncode)

    except KeyboardInterrupt:
        print("\n\nexiting...")
        exit(0)


if __name__ == "__main__":
    try:
        main()
    except FileNotFoundError as e:
        missing = e.filename or "<unknown>"
        print("\nError: download_map failed because a required tool/file is missing.", file=sys.stderr)
        print(f"  Missing: {missing}", file=sys.stderr)
        print("Hint: ensure `cargo` is installed and the `map_downloader` crate exists.", file=sys.stderr)
        sys.exit(127)
    except subprocess.CalledProcessError as e:
        print("\nError: map download command failed.", file=sys.stderr)
        print(f"  Command : {' '.join(str(x) for x in e.cmd)}", file=sys.stderr)
        print(f"  Exit    : {e.returncode}", file=sys.stderr)
        print("Hint: rerun the command directly to inspect detailed error output.", file=sys.stderr)
        sys.exit(e.returncode)
    except Exception as e:
        print(f"\nError: download_map failed unexpectedly: {e}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        print("\n\nexiting...")
        exit(0)
