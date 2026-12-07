#!/usr/bin/env python3
"""Thin launcher for the map downloader.

Checks the options, turns them into the downloader's environment and replaces
itself with one `map_downloader --session` process (built by cargo first).
That process runs every phase (planning, imagery, terrain, buildings) and, on
a terminal, draws one full-screen UI for the whole run: the region picker,
progress, the event log, failure prompts and the settings screen. Off a
terminal (CI, logs, pipes, --non-interactive) it prints plain lines and
--on-failure decides what happens to tiles or chunks that use up their retries.
"""
import argparse
import os
import sys
from pathlib import Path

CARGO = ["cargo", "run", "--release", "-p", "map_downloader"]

# High-detail regions the downloader can add (map_downloader/src/profile.rs
# SELECTABLE_REGIONS). Rough storage for zoom 9-17 satellite JPEG tiles at
# about 25-40 KB each; actual size depends on the imagery.
REGIONS = [
    ("urrg", "URRG launch field (Potter, NY)", 12_474, (300, 490)),
    ("ub", "UB campus (Buffalo, NY)", 7_246, (180, 280)),
    ("midland", "Midland, TX (city, airport, launch site)", 12_807, (320, 510)),
]
FAILURE_POLICIES = ("quit", "skip", "retry")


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


def interactive(args: argparse.Namespace) -> bool:
    """The downloader draws its terminal UI (and the region picker) only here."""
    return (sys.stdin.isatty() and sys.stdout.isatty() and not args.non_interactive
            and not args.test and not args.repair_tile and not os.environ.get("CI"))


def phases(args: argparse.Namespace) -> list[str]:
    """The phases of the run: imagery, then the terrain (DEM), then the
    OpenStreetMap buildings for the same high-detail regions. Repairs touch the
    imagery only."""
    if args.repair_tile:
        return ["imagery"]
    bundle_possible = (not args.no_bundle and not args.via_tiles) or args.test
    only = args.terrain_only or args.buildings_only
    if only and not bundle_possible:
        raise SystemExit("Error: terrain and buildings download only into their bundles; remove --no-bundle/--via-tiles.")
    out = []
    if not only:
        out.append("imagery")
    if (args.terrain_only or (not only and not args.no_terrain)) and bundle_possible:
        out.append("terrain")
    if (args.buildings_only or (not only and not args.no_buildings)) and bundle_possible:
        out.append("buildings")
    return out


def session_args(args: argparse.Namespace, regions_chosen: bool) -> list[str]:
    """Arguments of `map_downloader --session`."""
    out = ["--session", "--phases", ",".join(phases(args))]
    if args.test:
        out.append("--test")
    for tile in args.repair_tile:
        out += ["--repair-tile", tile]
    if args.non_interactive:
        out.append("--non-interactive")
    if args.on_failure is not None:
        out += ["--on-failure", args.on_failure]
    if not regions_chosen and interactive(args):
        out.append("--pick-regions")
    return out


def launch(cmd: list[str], cwd: Path, env: dict[str, str]) -> None:
    """Replaces this process with the downloader, so it owns the terminal
    (keys, Ctrl-C, the full-screen UI) and its exit status is the run's."""
    print(f"Running: {' '.join(cmd)} (cwd={cwd})", flush=True)
    os.chdir(cwd)
    os.execvpe(cmd[0], cmd, env)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Download offline map tiles.")
    parser.add_argument("--profile", choices=["groundstation", "rrls"], default=None,
                        help="Coverage preset: rrls downloads only UB, URRG and Midland into its own bounded dataset; default keeps normal GroundStation coverage.")
    parser.add_argument("--regions", default=None, metavar="urrg,ub,midland",
                        help="High-detail regions to download, one or more of urrg, ub, midland. "
                             "Without it the terminal UI asks first (on a terminal).")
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
        help="Deepest DEM zoom (MAP_TERRAIN_MAX_ZOOM, default 13, at most 15).",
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
        "--overpass-url", action="append", default=None, metavar="URL",
        help="Overpass host for the buildings, in order of preference; repeat it (or give a comma-separated list) "
             "for failover: a chunk moves to the next host at once when one is busy, failing or slow "
             "(MAP_BUILDINGS_OVERPASS_URLS; default overpass-api.de, then lz4.overpass-api.de).",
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
             "leftover once its tiles are verified in the bundle. The terminal UI asks when it finds any.",
    )
    parser.add_argument(
        "--min-free-mib", type=int, default=None,
        help="Keep at least this much disk space free during bundle download (default: 2048 MiB).",
    )
    parser.add_argument(
        "--non-interactive", action="store_true",
        help="Plain output instead of the full-screen terminal UI, even on a terminal (automatic off a terminal "
             "and when CI is set). Failures follow --on-failure.",
    )
    parser.add_argument(
        "--on-failure", choices=FAILURE_POLICIES, default=None,
        help="Without the terminal UI: what happens to a tile or buildings chunk that used up its retries. "
             "quit (default): requeue it once at the end of its level, then stop the run; skip: requeue once, then "
             "skip it (the run finishes without it, skips pruning and exits 3); retry: requeue it up to 5 times, "
             "then stop. In the terminal UI you are asked instead.",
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
        regions = parse_regions(args.regions) if args.regions is not None else None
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
    if args.overpass_url:
        urls = []
        for value in args.overpass_url:
            for url in value.replace(",", " ").split():
                if not url.startswith(("https://", "http://")):
                    print(f"Error: --overpass-url {url!r} is not an http(s) URL.", file=sys.stderr)
                    sys.exit(2)
                if url not in urls:
                    urls.append(url)
        if urls:
            env["MAP_BUILDINGS_OVERPASS_URLS"] = ",".join(urls)
            print(f"Overpass hosts, in order: {', '.join(urls)}")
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

    launch(CARGO + ["--"] + session_args(args, regions is not None), cwd=repo_root, env=env)


if __name__ == "__main__":
    try:
        main()
    except FileNotFoundError as e:
        missing = e.filename or "<unknown>"
        print("\nError: download_map failed because a required tool/file is missing.", file=sys.stderr)
        print(f"  Missing: {missing}", file=sys.stderr)
        print("Hint: ensure `cargo` is installed and the `map_downloader` crate exists.", file=sys.stderr)
        sys.exit(127)
    except Exception as e:
        print(f"\nError: download_map failed unexpectedly: {e}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        print("\n\nexiting...")
        exit(0)
