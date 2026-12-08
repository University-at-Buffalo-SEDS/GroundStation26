# Watch direct link

The Apple Watch and Wear OS companions normally get their data from the phone
app. iOS suspends the phone app in the background, so the watch can also talk
to the station itself over its own network (Wi-Fi, LTE, or the system's
Bluetooth proxy through the phone). Code: `backend/src/watch.rs`, watch-token
handling in `backend/src/auth.rs`. Client side: the frontend
`docs/watch-companion.md`.

## Watch token

`POST /api/auth/watch-token` `{"device_id":"<phone install id>","commands":["Abort","Dump"],"voice":true}`
with a signed-in phone session returns
`{"token":"gsw1.…","device_id":…,"expires_at_ms":…,"commands":[granted],"voice":true|false}`.

* Issued only to a named, non-anonymous session; never to a watch token.
* `commands` is narrowed to the commands the account may send now **and**
  that are watch-eligible (below), deduplicated, at most 64 (the watch Actions page offers every
  watch-eligible command of the mode). A viewer gets a
  read-only token.
* `voice` (optional, default false) asks for voice chat. It is granted only
  when the account may transmit on voice chat now (`voice_transmit`, or the
  admin role), and stored with the commands
  (`allowed_commands_json` = `{"commands":[…],"voice":true}`; a plain array
  means no voice).
* One token per account and `device_id`: issuing again replaces the old
  one. The token never outlives the issuing session (and at most 30 days).
* Only a SHA-256 digest is stored in `auth_sessions`
  (`session_type = watch|<device>|<issuing-session fingerprint>`).
* Revocation: `POST /api/auth/watch-token/revoke` `{"device_id":…}` (or `{}`
  for every watch token of the account); signing the issuing phone session
  out (`/api/auth/logout`) revokes its watch tokens; the watch may sign
  itself out with its own token; disabling or deleting the account stops
  the token at once.

A watch token resolves to a narrow principal: no roles (so no administrator
authority), view data, and only the granted commands that are still
watch-eligible and still allowed for the account; voice chat only when it
was granted and the account still has voice permission; no calibration,
checklist, camera, stream-management or clock permissions. The router
additionally limits watch tokens to `GET /api/watch/status`,
`POST /api/command`, `POST /api/auth/logout`, `POST /api/proximity/report`,
`GET /api/voice/status`, `GET /api/voice/ws` and
`GET /tiles/{z}/{x}/{y}[.jpg]` (decimal indices only); every other request
with a watch token (including `/ws?token=` and any query-string token) gets
HTTP 403. The voice socket authenticates inside the connection, so
`voice.rs` itself refuses a watch token without the voice grant, and the
audience commentary socket refuses every watch token. See
`docs/backend/crew-voice.md` "Watches" for the codec and the phone/watch
echo rule.

The tile endpoint is read-only: it serves the station's offline map bundle
(the same tiles the map tab shows) and no telemetry. The watch uses it for
the compass map background in direct mode, fetching only the few tiles of
its current view that the phone has not already sent it (at most six at a
time, a missing tile not again for a minute).

## Watch-eligible actions

The watch's Actions page shows every entry of `GET /api/watch/actions`
(signed-in phone session); the watch dashboard highlights some of them and
items pages may carry at most two buttons each:

```json
{"actions":[{"cmd":"Dump","label":"Dump","section":"fill_system","section_label":"Fill system","role":"valve_dump","abort":false,"enabled":false,"reason":"…",
             "confirm":{"title":"Dump?","message":"Opens the dump valve.","button":"Dump"}},
            {"cmd":"Abort","label":"Abort","section":"safety","section_label":"Safety / Abort","role":"danger","abort":true,"enabled":true}],
 "excluded":[{"cmd":"Launch","reason":"Launch-class actions are not offered on the watch."}],
 "max_per_page":2,
 "dashboard":{"items":["altitude","velocity","tank_pressure","loadcell_mass"],"actions":["Abort"]}}
```

* The candidates are every command of the served Actions tab that
  `POST /api/command` accepts in this mode (so the GSE sequence buttons
  Start fill, Pause fill, Cancel fill, Nitrogen test, Turbocharge and Valve
  self-test are included) followed by the station's command catalog
  (`watch::catalog_commands`). The umbilical catalog alone has no GSE
  sequences, and the phone marks a layout button the station does not list
  as "Not permitted for your account", even for an admin.
* `actions` are in the served layout's Actions-tab order (commands the
  layout does not list follow in catalog order) with the layout's `label`
  and, when the layout has one, its `confirm` text; the phone groups them by
  `section` the way its Actions tab does and titles each group with
  `section_label` (the section's operator label, as in the mode profile's
  `section_labels`; docs/backend/station-modes.md). The served layout's
  `actions_tab.actions[]` carry the same `section` and `section_label`.
  `role` is the button's colour role (`sequences::control_role`: `danger`
  for Abort, one role per valve by function — `valve_dump`, `valve_vent`,
  `valve_pilot`, `valve_nitrogen`, `valve_nitrous`, `fill_lines` — then
  `fill_sequence`, `ignition`, `fc`, `av_bay`, `recovery`, `testing`,
  `neutral`); the layout's actions carry the same `role`. Clients colour a
  button from their one shared role table (UI `watch/action-roles.json`),
  so the phone, web app and both watches tint it alike; the station serves
  only the key, never colours. An absent or unknown role falls back to the
  section's role in that table. A command the layout does not
  label (or labels with its own command name) gets its operator label from
  `watch::UNLISTED_LABELS` (`ContinueFillSequence` is "Continue fill"), else
  the readable form of the command name (`readable_command`: `ReinitIMU` is
  "Reinit IMU"); `label` is never a raw command name.
* `dashboard` is the watch dashboard a user gets until they arrange their
  own: watch item ids (propulsion only in test-fire mode) and the default
  highlighted actions (`Abort`, when the account may send it).

The list holds the current mode's Actions-tab commands the account may send,
minus the excluded ones:

* Launch class: `Launch`, `GroundStationLaunch`, `ResetLaunchLatch`,
  `TogglePhysicalLaunchMode`, `ToggleLaunchInterlock`;
* pyro: `Igniter`, `IgniterSequence`, `DeployParachute`, `ExpandParachute`;
* `IgtEnter` and `IgtLivePyro` (ticketed, typed confirmation in the full app);
* `RecoverStation` (an HTTP action with its own flow) and the HITL bench
  (Testing section) controls.

`watch::WATCH_SAFE_OVERRIDES` is the explicit list that would mark one of
those watch-safe; it is empty. A press is an ordinary `POST /api/command`
with the watch token, so authorization, the action policy, mode gating and
admission are exactly those of a phone press. Abort is always pressable.

## Status

`GET /api/watch/status?units=metric|imperial&actions=Abort,Dump&stale_after_s=30`
(watch token or any session with view access) returns the phone snapshot's
data keys in a few KiB:

```json
{"v":1,"seq":<server ms>,"mode":"live","source":"direct",
 "station":{"name":"GroundStation","role":"primary","link":"connected","address":"","telemetry_age_ms":350},
 "items":{"altitude":{"label":"Altitude","text":"1234","value":1234.0,"unit":"m","age_ms":200,"stale":false,"level":"normal"}},
 "targets":[{"id":"rocket","label":"Rocket","lat":…,"lon":…,"alt_m":…,"age_ms":3000,"stale":false,"source":"Rocket GPS","fallback":false,"heading_deg":40.0,"heading_source":"attitude"}],
 "actions":{"Abort":{"enabled":true},"Dump":{"enabled":false,"reason":"…","active":true}},
 "link_timeout_s":15,
 "motor":{"required_impulse_ns":10400,"available_impulse_ns":11050,"margin_ns":650,"margin_pct":6.3,
          "liquid_burn_s":4.6,"vapour_burn_s":1.4,"label":"Prediction (model estimate)"}}
```

The live `rocket` target carries `heading_deg` (compass degrees, clockwise from
true north) and `heading_source`: `attitude` (the FC's attitude estimate,
docs/vehicle-attitude.md, also at rest on the pad) or, only without any
attitude, `gps_course` (GPS_NAV's ground velocity, at least 1 m/s, under 10 s
old). Without either, and on a saved position or any other target, both keys
are absent and the watch draws its plain dot. The watch points the rocket's
arrow along it, turned with the map.

`motor` (absent until the station has a motor prediction) is the live
predictor's `motor_prediction.summary` (docs/live-prediction.md, "Motor
prediction"): the total impulse needed for the target apogee, the impulse the
current or planned fill gives and the margin, and the predicted liquid and
vapour burn times. Numbers only, for the watch to show as it chooses; any of
them may be null (no target, no physics motor).

The `t_clock` item carries the launch clock as `clock: {kind, ms}`: `idle`
with `ms` the countdown length the next Launch runs (text `T- 00:10`),
`tminus` with the time left, `tplus` with the time since T-0, all in whole
seconds like the UI header; with no clock the text is `T- --:--`.

Read-only; it changes nothing. The item list mirrors the phone registry
(`watch.rs ITEMS`; keep it in sync with the frontend
`watch_companion/registry.rs`). A telemetry item's channels come from the
layout's `watch_items` (`[{id, channels:[{data_type, sender_id?, index}]}]`)
when it lists that item, as on the phone, else from `ITEMS`; the shipped
layouts list exactly the built-in channels. A telemetry item older than its
stale limit (10 s, 30 s for GPS and the AV battery) reads `"text":"No data"`
with no `value` and no `unit`, `stale: true` and its `age_ms`: never the old
number (the UI's shared sensor rule, `sensor_freshness.rs`).
A position that is no fix (0, 0, not a number or out of range;
`geo_valid::valid_lat_lon`, `docs/backend/station-positions.md`) is no
target, and `gps_altitude` reads `"text":"No fix"` with no `value` whenever
there is no live rocket target (only a saved fallback or none).
`actions` reports only commands the caller
may send; `active` (absent when false) says the control's output is
confirmed on/open (`actuated`), so the watch lights that button as the phone
does. The badges the phone adds (Complete, Unconfirmed, ...) and the colour
role come only from the phone's snapshot (its pages carry each action's
`role`). The watch takes pages, settings and the catalog from the phone's
last snapshot.
