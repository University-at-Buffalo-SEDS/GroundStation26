#!/bin/sh
# One-time host setup for the admin-only "Power off" / "Reboot" buttons.
# Run as root on the station host (the Pi), from the GroundStation checkout:
#   sudo deploy/host-power/install.sh
# With no argument the GS directory is found automatically:
#   1. the WorkingDirectory of the seds-ground-station systemd unit, if that
#      unit exists (the backend's data root is <dir>/data);
#   2. otherwise the checkout this script lives in.
# An explicit directory can still be given: sudo deploy/host-power/install.sh DIR
# The GS directory is the one whose ./data is mounted at /app/data in Docker
# (or the working directory of a native systemd service).
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
SERVICE_UNIT="${GS_SERVICE_UNIT:-seds-ground-station}"

unit_working_dir() {
    command -v systemctl >/dev/null 2>&1 || return 0
    dir="$(systemctl show -p WorkingDirectory --value "$SERVICE_UNIT" 2>/dev/null || true)"
    # systemd prefixes "!"/"-" modifiers and reports "" for an unknown unit
    dir="${dir#!}"
    dir="${dir#-}"
    [ -n "$dir" ] && [ -d "$dir" ] && printf '%s\n' "$dir"
    return 0
}

if [ "$#" -ge 1 ]; then
    if [ ! -d "$1" ]; then
        echo "GroundStation directory '$1' does not exist." >&2
        echo "Run without an argument to find it automatically." >&2
        exit 2
    fi
    gs_dir="$(cd "$1" && pwd)"
    source_note="given on the command line"
else
    found="$(unit_working_dir)"
    if [ -n "$found" ]; then
        gs_dir="$(cd "$found" && pwd)"
        source_note="WorkingDirectory of $SERVICE_UNIT.service"
    else
        gs_dir="$(cd "$here/../.." && pwd)"
        source_note="the checkout this script is in"
    fi
fi
echo "GroundStation directory: $gs_dir ($source_note)"

[ "$(id -u)" -eq 0 ] || { echo "run as root (sudo)" >&2; exit 1; }
install -m 0755 "$here/gs-host-power.sh" /usr/local/sbin/gs-host-power.sh
for unit in gs-host-power.path gs-host-power.service; do
    sed "s|@GS_DIR@|$gs_dir|g" "$here/$unit" > "/etc/systemd/system/$unit"
done
install -d -m 0755 "$gs_dir/data/host-power"
rm -f "$gs_dir/data/host-power/request"
echo "installed $(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$gs_dir/data/host-power/helper-installed"
systemctl daemon-reload
systemctl enable --now gs-host-power.path
echo "GroundStation host power helper installed for $gs_dir"
