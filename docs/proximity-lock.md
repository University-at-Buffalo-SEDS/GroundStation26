# Personnel proximity lock

An optional lock that refuses arming and pressurizing while people are near
the pad. Each participating phone or computer works out **on the device**
whether it is within a set distance of the **pad** (the saved pad station
position, see [backend/station-positions.md](backend/station-positions.md);
never the live or manual rocket position), and tells the station only "in
range" or "out of range". The station never receives or stores a location.

The station is the only authority on which commands the lock gates: its
settings hold the exemptions, it serves the resulting lists in the status,
and it enforces them on every command path. Clients hold no command names.

The frontend side (permission prompts, background reporting per platform,
the device test checklist) is in the UI repository's `docs/proximity-lock.md`.

The proximity lock never sends a location. The separate recovery search
([backend/recovery-search.md](backend/recovery-search.md)) is the only
feature that shares a track. It needs its own explicit opt-in on each device,
only while an operator runs a search, and the proximity lock does not use it.

## Summary

| | |
| --- | --- |
| Default | Off. An administrator opts the station in (Settings > Safety). |
| Who takes part | Every signed-in device, once the station is opted in, unless its user opts out on that device. A denied location permission counts as opting out. |
| What a device sends | `participating`, `in_range` (true / false / null = cannot tell), an accuracy class, the kind of reference, a heartbeat counter. Never a latitude, longitude, distance or bearing. |
| What is refused | New **arming**, **fill sequence** and **launch sequence** commands, per class as configured, minus the exemptions. Manual valve commands are never refused. Served as `blocked_commands`. |
| What is never refused | The always-allowed set `NEVER_GATED` (no class exists for them, whatever the settings say): Abort, Pause fill, Cancel fill, Dump, NormallyOpen, NitrogenClose, NitrousClose, and the manual valve opens Nitrogen, Nitrous and Pilot (the single-valve toggles the valve controls send: pad crew work valves by hand next to the vehicle); plus Stop, vent, PILOT close, igniter off, Rewind, Reset, Recover and every FC evaluation/abort command (unclassified). By default also the valve self-test and the nitrogen pressure test (exempt; an administrator may gate them again). Served as `allowed_commands`. |
| No pad set | With the lock on and no pad position saved, distance cannot be checked: nothing is refused for proximity, the status warns ("no pad location is set at the station, so distance cannot be checked … (warning only)"), devices near the pad are not detected and the automatic fill pause cannot trigger. Unknown devices only warn then, as always. |
| Pad cleared or moved | An in-range or out-of-range report holds only for the pad it was measured against. When the pad is cleared every such report is dropped at once (the device shows "cannot tell: no pad location set at the station"), so an old "someone near the pad" never outlives the pad; when it is moved, devices are unknown until their next report. |
| Already running | Continues, except a fill or supercharge, which a confirmed in-range report pauses automatically (`auto_pause_fill`, see below). Nothing else is actuated. |
| Devices that stop reporting | "Unknown" after the heartbeat timeout (default 60 s). They **only warn**: listed by name, never refused for (arming, fill, launch); the warning clears by itself when the device reports again. |
| Override | Anyone with command permission (`send_commands`), 1–30 min, with a reason and a confirmation; logged and shown to every client; ends early on request. Two scopes: the whole lock, or one device (ignore a stuck or crashed device). Available in every station mode. |

## Settings

`GET /api/proximity` (ViewData) returns the status, including the settings.
`PUT /api/proximity/settings` (administrator; partial; unknown fields
refused) changes them. They persist in `proximity_lock.json` in the station's
data directory (next to `igt_settings.json`). Each station has its own
settings: configure the primary and the RRLS.

| Field | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | false | | The lock is on. Turning it off forgets every device and ends an override. |
| `radius_m` | 150 | 25–2000 | Lockout radius around the pad. |
| `exit_margin_m` | 30 | 5–500 | Hysteresis: a device in range leaves only beyond radius + margin (see below). |
| `blocks.arming` | true | | Postinit, operator Advance (AdvanceFlightState / phase step), the ground test entry confirm (IgtEnter, IgtThrust: its pyros fire), and the automatic Fill → Armed publication (which waits). |
| `blocks.fill` | true | | Fill sequences: StartFill (and the recorded Fill), ContinueFillSequence, Turbocharge, and NitrogenTest and ValveSelfTest unless exempt. |
| `blocks.manual_valves` | — | | Retired: still accepted in a request or saved file and ignored, no longer served. Manual valve commands are never gated. |
| `blocks.launch` | true | | Launch, GroundStationLaunch, IgniterSequence, Igniter that would turn on, Pilot that would open. Launch also needs Armed. |
| `stale_policy` | `warn` | `warn` | What an unknown device does: always warn. The retired `block` is refused in a request (400) and read as `warn` from a saved file. |
| `heartbeat_timeout_s` | 60 | 30–600 | A participating device silent this long is unknown. Devices report every 15 s. |
| `exempt_commands` | `["Abort", "CancelFill", "PauseFill", "ValveSelfTest", "NitrogenTest"]` | names from `gateable_commands` or the never-gated safing commands, once each | Commands that run whatever the lock says. Removing a never-gated safing command changes nothing. |
| `auto_pause_fill` | true | | A confirmed in-range report pauses a running fill or supercharge (below). |

Exemptions in a file from before they existed default to the list above, so
the nitrogen pressure test becomes exempt on upgrade; nothing else changes.

A toggle (Nitrogen, Nitrous, Pilot, Igniter) is refused only in its opening
direction: the station judges the direction from the requested or confirmed
output state, and an unknown state counts as opening. The explicit closes
(`NitrogenClose`, `NitrousClose`) are never refused.

Every change is an audit event (see Audit).

## Reports (privacy model)

`POST /api/proximity/report`, signed in (a session, or a watch token: the
watch-token scope allows this one path). Exactly these fields; anything else
is a 400 (`deny_unknown_fields`):

```json
{"v": 1, "device_id": "prox-…", "device_name": "Alex's iPhone", "platform": "ios",
 "participating": true, "in_range": true, "accuracy": "high", "reference": "rocket",
 "background": true, "opt_out": null, "cannot_tell": null, "seq": 42,
 "sent_ms": 1763600000000}
```

- `accuracy` is a class (`high` ≤ 20 m, `medium` ≤ 100 m, `low`), not metres.
- `reference`: `pad`, the only value (the status's `pad`). Without a pad the
  device sends `in_range: null` with `cannot_tell: "no_reference"`. A report
  with any other reference is refused (400).
- `opt_out` (when not participating): `user`, `permission_denied`, `unsupported`.
- `cannot_tell` (participating with `in_range: null`, optional): why the
  device cannot tell: `no_fix` (no recent location fix on the device),
  `no_reference` (the station has no pad position), `awaiting_permission` (the location prompt is not answered).
  Ignored when `in_range` is set or the device does not participate.
- Freshness is the station's receive time; `sent_ms` is informational.

The station keeps, in memory only, per account and device: the name, the
platform, the flags above and the last receive time. A restart forgets every
device. Nothing is kept while the lock is off. The status lists device names
and states; the recording (`GS_PROXIMITY_LOCK` rows) logs only the lock state
and the counts. The only coordinates in the status are the pad's (`pad`), the
geofence centre the devices measure against; that is the vehicle's place,
never a person's.

Tests: `proximity_lock::tests::reports_with_any_location_field_are_refused_and_nothing_is_stored`
(GS) and `the_serialized_report_carries_no_coordinates_distance_or_bearing` (UI).

### On the device

The device evaluates against the reference:

- **Conservative accuracy**: if the fix's accuracy circle reaches the radius
  (`distance − accuracy ≤ radius`) the device is in range. An unknown accuracy
  counts as 100 m.
- **Hysteresis**: a device in range leaves only when `distance − accuracy >
  radius + exit_margin`, so it must be beyond the radius by at least the margin
  or its accuracy, whichever is larger, and does not flap at the edge.
- A fix older than 5 minutes, or no reference, gives `in_range: null`.

### Rate limits

At most 12 reports per 30 s per device (429 beyond), 8 devices per account,
256 devices per station. Devices send every 15 s and at once on a change;
opted-out devices repeat every 5 minutes.

## Enforcement (safety model)

While the lock is on and at least one participating device with a fresh report
is in range, the station refuses the blocked
commands with **409**:

```
StartFill refused. Proximity lock: 1 person within 150 m of the pad (Alex's iPhone).
```

Where it applies (one decision, `proximity_lock::refusal`):

- `POST /api/command` and the websocket command path (`web.rs`), including
  commands an RRLS forwards (they are admitted through the same path);
- the physical panel: the controls are disabled in the action policy, which
  the panel's buttons and LEDs follow; a press says why;
- the ground test entry confirm (`/api/igt/confirm`);
- the automatic Fill → Armed publication (`operational_policy`), which waits
  and says so once;
- the action policy: blocked controls are disabled with the reason as their
  tooltip; a control already disabled for another reason keeps it, with
  "Also: Proximity lock: …" added.

The same reason is in the status (`reason`), the websocket frame
`ProximityLock`, the About safety catalog (section "Personnel proximity
lock", with the live state), and the line a client shows at a refused
command when it is tried.

### Mid-fill: automatic pause

The lock refuses **new** gated commands. In addition, with
`auto_pause_fill` (default on), when a participating device that is not
ignored reports a **confirmed** in-range (`in_range: true`, fresh) while a
nitrous fill (engine phase FillSetup or Filling, or the fill trim
controller) or a supercharge runs, the station pauses it: exactly the
operator's Pause fill (`gse::pause_fill_for_proximity` runs
`handle_command_inner(PauseFill)` under the operator dispatch claim, the same
path as the sequence card's Pause; the supercharge ends and the engine closes
every valve, supplies first). It is a warning and a notification to every
client naming the devices and the radius (the station never knows a
distance), and an audit event (`auto_paused`): the station acted on the
operation in progress.

- Never resumes: the operator resumes (Start fill), which stays gated while
  someone is in range (or needs the override or an ignore).
- Unknown, stale or non-reporting devices never pause and never block; they
  warn.
- Not while the lock is overridden, and not for the valve self-test, the
  nitrogen pressure test or cold flow; nothing else (aborts, automatic
  aborts, launch) is touched.
- Checked after every report and every second (`proximity_lock::apply_auto_pause`).

**Nothing is announced until someone tries a refused command.** A device
entering or leaving range, becoming unknown (stale or no location), opting
out, an override or ignore expiring, and the automatic Armed hold are audit
events and entries in the messages log only: no warning, notification or
toast. When someone attempts a refused command, only that client is told:
the 409 body above on `POST /api/command`, and in the action policy each
control the lock alone disables carries `attempt_message`, the one short line
the clients show at that control when it is tried ("Refused: proximity lock
(rylan's browser within 150 m)"),
with `disabled_reason` as the detail. A control also disabled for another
reason has no `attempt_message` and shows its reasons as before. Clients
may mark gated controls with a small lock badge; manual valve controls are
never disabled or marked. The full status stays in Settings > Ground
Station > Safety for anyone who looks.

### Stale or missing flags

A participating device that stops reporting (app killed, phone off, no
signal) is unknown after `heartbeat_timeout_s`. Opted-out devices are never
unknown. Freshness is the time since the device's last report, never how
long its answer stayed the same: a device that stays put and keeps sending
the same flag every 15 s is current however long it does (the station never
sees a position, only the flag). The device itself refreshes its fix on a
timer whether or not it moves, so a phone with a working fix that stands
still never turns "cannot tell"; it is stale only when its fixes stop
arriving or it loses the location permission (UI `docs/proximity-lock.md`).
Test: `an_unchanged_report_keeps_a_device_current_and_silence_makes_it_unknown`
(the same report every 15 s for 12 minutes stays current; silence is unknown
after 61 s).

**Decision (2026-12-08): stale is warn only. Since 2026-12-24 it is the
only behaviour** (Rylan: "a phone that drops should only warn since we do not
want to block launch for an offline client, if that client reconnects its
warning should auto dismiss rather than staying on screen"). An unknown
device never blocks arming, fill or launch, but it is not silent: the status
warning names it with its reason ("… not reporting or cannot tell (…);
unknown devices only warn"), and the device without a current fix shows its
own warning that the station cannot tell and does not block. The warning is
part of the live status, so it goes away by itself as soon as the device
reports again (test `the_warning_clears_by_itself_when_that_phone_reports_again`).
The trade-off: a person whose phone stopped reporting near the pad is not
caught. The `block` choice is gone: a settings change asking for it is
refused (400) and a settings file saved with it loads as `warn`, the rest of
the file kept (`proximity_lock/stale_warn_tests.rs`). A fresh in-range report
still blocks and still pauses a fill.

Recommendation: a pre-operation check that every pad-team phone shows
"reporting", and the team briefed that the lock is a backstop, not a
substitute for the range-safety roll call. An administrator can remove a
device that left (`POST /api/proximity/dismiss {"id"}`, listed by name in
Settings).

### Override

Two scopes, both available in every station mode (normal, testing,
test_fire, hitl, integrated_ground_test), both started by anyone with
command permission (`send_commands`; view-only sessions are refused 403)
with a reason, a confirmation and an expiry, both logged (with the
username) and shown to every client.
Abort is never blocked either way.

**Whole lock.** `POST /api/proximity/override {"minutes": 1–30, "reason":
"…", "confirm": true}` (the UI shows a confirm dialog). While active the lock
does not refuse and does not auto-pause, the
condition is still evaluated and shown ("Proximity lock overridden by admin
(8:30 left): pad team filling"), and the override is in the status and the
safety catalog.
`POST /api/proximity/override/end` (anyone with command permission) ends it
early; otherwise it expires by itself and the lock applies again at once.
Start and an early end are audit events and a warning/notification (an
operator deliberately changed what everyone may do); expiry is an audit event
only. Turning
the lock off ends it.

**One device.** `POST /api/proximity/ignore {"id", "minutes": 1–30,
"reason", "confirm": true}`: a device that is stuck in range, crashed, or
left near the pad stops blocking, warning and auto-pausing until the ignore
expires; every other device still counts. The device carries `ignored`
(`{by, reason, expires_ms, remaining_s}`), `counts.ignored` counts it and the
summary names it. `POST /api/proximity/ignore/end {"id"}` (command
permission) ends it early. Start (warning), end and expiry are audit events
(`ignored`, `ignore_ended`). Turning the lock off or removing the device
clears it.

## RRLS and relay setups

- Devices report to the station they are connected to.
- **Primary admission**: every blocked command is admitted on the primary,
  including those an RRLS user sends (the RRLS forwards them over the radio
  and the primary admits them through the same path). The primary's lock
  (its devices) applies to all of them.
- **RRLS**: an RRLS evaluates the devices that report to it (with its own
  settings). It refuses forwarding a blocked command while its own lock is
  active (409, before anything is sent), and adds its reason to the primary's
  mirrored action policy. A forwarded command therefore passes both locks.
- **RRLS takeover**: while the primary is out of range the RRLS admits only
  AV-bay recovery commands (parachute, evaluation, reinit); fill, launch and
  ignition are unavailable anyway, so the lock has nothing more to refuse.
- **Gap**: devices connected only to the RRLS do not block a command sent
  from the primary, because the flags are not relayed over the radio. In
  practice the RRLS network is at the recovery site; pad team phones should be
  on the primary's network. Relaying a one-byte summary over the mesh is an
  open question (radio budget).

## Audit

`GET /api/proximity/audit` (ViewData) returns the last 200 events; each is
also a station message (persisted with the recording database's messages) and
a log line. Events: settings changed (who, each field before → after), a
device entered range / left range / became unknown / opted out (and why) /
opted back in, a device removed (by whom), override started / ended /
expired, and every refused command (command, actor, reason). Device names and
accounts only; never a place.

## Status

```json
{"settings": {…}, "heartbeat_interval_s": 15, "active": true, "condition": true,
 "reason": "Proximity lock: 1 person within 150 m of the pad (Alex's iPhone)",
 "warning": null,
 "summary": "Proximity lock: 4 devices reporting, 1 in range (Alex's iPhone), 2 opted out",
 "counts": {"reporting": 4, "in_range": 1, "unknown": 0, "opted_out": 2, "ignored": 0},
 "devices": [{"id": "3fa2…", "name": "Alex's iPhone", "user": "alex", "platform": "ios",
              "state": "in_range", "accuracy": "high", "reference": "pad",
              "background": true, "last_report_ms": 1763600000000}],
 "override": null, "pad": {"lat_deg": 42.0, "lon_deg": -78.0},
 "blocked_commands": ["Postinit", "AdvanceFlightState", …],
 "allowed_commands": ["Abort", "CancelFill", "PauseFill", …, "ValveSelfTest", "NitrogenTest"],
 "gateable_commands": ["Postinit", …]}
```

Contract fixtures: `backend/tests/contract-fixtures/proximity/`
(`status-active`, `ignore`, `status-no-pad`).

A device in state `unknown` also carries `unknown_reason` (words: "no
report for over 60 s", "cannot tell: no recent location fix on the device")
and, while it still reports, `cannot_tell` (the report's reason).

The unknown warning names each unknown
device with its reason, e.g. "Proximity lock: 1 participating device not
reporting or cannot tell (rylan's iPhone: cannot tell: no pad location set
at the station); unknown devices only warn". Set the pad in Station
positions.

`active` is true while the lock refuses; `condition` is true while someone is
in range, overridden or not. A
missing pad is only a `warning`.

## Platform limits (summary)

| Platform | Reports |
| --- | --- |
| iOS | In the background with "Always" (background location updates, region monitoring around the pad, significant-change monitoring; ~100 m accuracy and a 50 m filter while more than 1 km outside the fence, ~10 m and 5 m near it). With "While Using", while the app runs (iOS keeps updates started in the foreground going until the app is suspended or killed). |
| Android | In the background through a location foreground service (a notification shows it) and a Geofencing API fence, with "Allow all the time"; with "While using the app", while the app is open. |
| macOS, Windows, Linux | While the app is open; best effort. |
| Web | While the page is open and visible (browser Geolocation API). |
| Watches | Do not take part. |

When a device cannot report (app killed, suspended, page closed), its
heartbeats stop: after the heartbeat timeout it only warns.

## Code

- `backend/src/proximity_lock.rs`: settings, reports, evaluation, override,
  device ignore, automatic fill pause, audit, routes; `proximity_lock/tests.rs`,
  `gse/pause_resume_tests.rs` and `gse/turbocharge/tests.rs` (automatic pause).
- `backend/src/gse/tick.rs`: `fill_or_turbocharge_running`,
  `pause_fill_for_proximity`.
- The pad: `antenna_positions.rs` (`saved_pad`), read by
  `proximity_lock::configured_pad`.
- Admission hooks: `web/commands.rs` (`dispatch_command_inner`), `web/ws_control.rs` (websocket commands),
  `command_proxy::submit_with_origins` (RRLS forward), `igt.rs`
  (`post_confirm`), `gse/operational_policy.rs` (automatic Armed),
  `state/notifications_and_policy.rs` (`action_policy_snapshot`), `gpio_panel.rs` (press notice).
- `safety_catalog_rules_boards.rs`: section `proximity`.
