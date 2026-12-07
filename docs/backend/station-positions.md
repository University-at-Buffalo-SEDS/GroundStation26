# Saved station positions

Settings → Ground Station → Station locations stores independent GroundStation, RRLS,
pad and manual rocket coordinates, and the rocket mode. The same form edits
the FC launch site (below), so every saved location is set in one place.

- **Pad**: the personnel proximity lock's geofence centre
  ([../proximity-lock.md](../proximity-lock.md)). Nothing else reads it. A
  file from before the pad existed loads with no pad (the lock then refuses
  the gated commands and the clients warn once that it is not set); the
  rocket position is never copied in.
- **Launch site** (primary station only): the FC's launch site
  ([../integrated-ground-test.md](../integrated-ground-test.md) 7.4), the
  centre of its GPS acceptance window and altitude window. Latitude,
  longitude and altitude in metres above sea level (required; a device's
  altitude is filled when it reports one and should be checked). It is not
  stored in this file and not shared with a paired station; the station
  keeps it as before (`data/fc_launch_site.json`) and sends it to the FC.
  Clearing the row resets it to the FC's compiled default. The station's
  pad GPS check ("GPS latitude/longitude out of bounds (launch site check)",
  `safety_task.rs:gps_pad_bounds`) is centred on it too: with no site it is
  the compiled site's box (latitude 25 to 36.5, longitude -106.5 to -93.5),
  and a configured site moves that box onto the site (about -6.8/+4.7°
  latitude, -4.5/+8.5° longitude). A (0, 0) or non-finite fix is no fix and
  does not warn. Saving a changed
  launch site asks for confirmation first, with the source and accuracy.
- **Rocket** and `rocket_mode`: the manual rocket position and when it is
  served as the rocket position in `GET /api/antenna/status`: `auto`
  (default; a fresh rocket GPS fix wins as soon as it arrives, else the
  manual position, else the last stale fix), `manual` (the manual position
  only) or `gps` (live GPS only, as before). A manual rocket position has
  `manual: true`, `age_ms: 0` and source "Saved rocket (…)". It feeds what
  the rocket position already fed (the map, antenna aiming, link prediction,
  the watch) and nothing else: the launch GPS-lock check
  (`antenna::rocket_launch_fix_locked`) reads the live fix only, and no
  flight, fill or abort logic reads the served rocket position.

The station rows: Enter latitude/longitude (a decimal comma such as `43,02` is
accepted), optionally altitude, or press **Use this device’s location** under the
relevant station. Location access runs only after that action and makes a single
fresh request (no watch, high accuracy, no cached fix, 20 s device timeout and a
30 s overall limit that also covers an unanswered permission prompt). The result
only fills that station's draft, labelled with its accuracy; denial, timeout or an
unavailable location leaves the draft intact with a specific message. Nothing is
stored until Save. Save applies both rows, and Clear removes a position only after
Save. Each row shows whether it was typed or copied from a device, and the page
shows when and by whom positions were last saved.

Where the device location comes from:

- Web: the browser's geolocation. It needs a secure context, so open the station
  over `https://` (port 443, self-signed certificate); over plain HTTP on port
  3000 the button explains this instead of failing silently. `localhost` counts
  as secure.
- Android app: the WebView's geolocation (HTTPS scheme, location runtime
  permission from `AndroidManifest.xml`).
- Desktop apps and iOS: the WebView does not grant page geolocation, so the app
  asks the operating system once — GeoClue on Linux, the Windows location service,
  and CoreLocation on macOS/iOS (`NSLocationWhenInUseUsageDescription`). Denied
  or restricted access is reported as such.

If a save meets HTTP 409 because positions changed elsewhere (another
administrator or a paired-station import), rows the operator did not edit are
refreshed with the newly saved values and edited rows keep their draft; the
operator saves again explicitly. A row edited on both sides is named so the
operator can choose to replace it or Reload.

The backend persists positions atomically in `backend/config/station_positions.json`
(or `GS_STATION_POSITIONS_PATH`). The file is runtime configuration, excluded from
Git. Concurrent edits receive HTTP 409 and preserve the unsaved form until Reload.
Application administrators may edit; telemetry viewers may read.

`GET /api/antenna/status` is the canonical map/alignment snapshot: fresh live GPS
wins, then a saved static position, then the last stale live fix. Saved positions
have `manual: true` and a source label distinguishing typed coordinates from a
copied device location. The map tab polls this snapshot and draws GS and RRLS
badges (solid for live GPS, dashed for a saved fallback) with a legend giving
coordinates, provenance, accuracy and fix age. They never create a rocket GPS lock or masquerade as a
live radio GPS report. Optional saved altitude has unknown datum and does not
claim a valid antenna elevation reference.

No fix is never a position: one rule (`backend/src/geo_valid.rs`,
`valid_lat_lon`) applies wherever the station takes in or serves a
latitude/longitude — rocket `GPS_DATA`/`GPS_NAV` rows, station GPS (GPSD or the
paired station's radio report), saved positions, the launch site, recovery
search tracks, the live flight track, replay trajectories and the watch status.
A position must be finite, within ±90°/±180° and not (0, 0) (both within
0.000001° of zero: a receiver without a fix, an unset field or a zeroed buffer
reads exactly that). Such a fix is dropped: the snapshot's `rocket`,
`ground_station`, `rrls` and `pad` are absent (`null`) instead, `GET /api/gps`
serves `rocket: null`, the watch status has no target and its GPS altitude
reads "No fix", text (logs, flight review summaries) says "No fix"
(`format_lat_lon`), and exports leave the field empty (`export_coord`; the
flight bundle's `gps_track.csv`, and `export_telemetry_csv.py` blanks lat, lon
and altitude of a rocket fix row without a real position). Saving (0, 0) as a
station, pad, rocket or launch-site position is refused (400); a file saved
with one before this rule loads with that row unset.

`GET /api/station_positions` returns the saved configuration and revision,
plus `launch_site` (the configured FC launch site `{lat_deg, lon_deg,
alt_msl_m}`, or `null` while the FC uses its compiled default) and
`launch_site_supported` (`false` on the RRLS, which does not set it);
`POST` takes `expected_revision`, `ground_station`, `rrls`, `pad`, `rocket`
and `rocket_mode` (the whole document: an omitted row is cleared) and an
optional `launch_site`: absent leaves it unchanged, `null` resets it, a site
sets it. A launch site that differs from the configured one needs an
administrator on the primary station and the FC's limits (|lat| ≤ 90,
|lon| ≤ 180, −500..9000 m MSL); it is checked before anything is saved (403
or 400), then applied as `PUT /api/fc/launch-site` would. The response has
the same shape as `GET`.
`GET /api/antenna/status` also carries `pad` (the saved pad, `manual: true`). Each coordinate
contains `latitude`, `longitude`, optional `altitude_m`/`accuracy_m`, and source
`manual` or `device_location`.

Paired installations share the saved coordinate content through the signed
mission-settings channel, using its existing bounded radio allowance. Each host
keeps its own file revision, editor and save time; live GPS and motion are never
part of this document. Imports wait for the existing safe Idle state. Concurrent
offline edits remain conflicts until an application administrator selects a
version in Paired settings. A simultaneous local edit also blocks replacement.
Synchronization does not send commands, publish a synthetic GPS lock or change
sequence qualification. Automatic station GPS remains separate from saved
configuration.

The isolated `station_positions_preview` example and
`tests/station-positions-browser.mjs` test bounds, decimal commas, synthetic device
location (success, denied, timeout, unavailable, unanswered prompt, insecure
page), the single-request options, reload persistence, per-row conflict merging,
explicit removal, and touch layouts at 320, 390, 844 and 1280 pixels without a
real station or GPS.
