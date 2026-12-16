# Settings access

Settings > Ground Station shows an account only the settings it may change.
There is no read-only, disabled or "needs permission" copy of a setting the
account may not change, and a section left with none is not listed.
Administrators see everything.

The station decides. `GET /api/station/settings/access` (ViewData,
`backend/src/settings_access.rs`) returns:

```json
{"version": 1, "settings": [
  {"id": "fill_targets", "section": "mission", "label": "Fill targets",
   "requires": [["send_commands"]], "editable": true},
  {"id": "paired_settings", "section": "network", "label": "Paired settings",
   "requires": [["admin"], ["calibration_edit"], ["send_commands"]], "editable": true},
  {"id": "parameter:n2o_regulator_set_psi", "section": "mission", "label": "N2O regulator set pressure",
   "requires": [["send_commands"]], "editable": true}
]}
```

- `id` names the control in the UI; `parameter:<id>` is a station parameter
  ([station-parameters.md](station-parameters.md)).
- `section` is a Settings > Ground Station section key (`mission`,
  `loadcells`, `sequences`, `flight`, `weather`, `network`, `safety`, `mode`, and the
  administration categories `users`, `pairing`, `locations`,
  `sequence_access`, `physical_panel`, `power`).
- `requires` is the permission the setting's write handler enforces: any one
  inner list, with all of its needs together. Needs: `signed_in` (not
  anonymous), `send_commands`, `command:<name>` (`send_commands` and the
  command in the account's command list; an empty list allows every
  command), `calibration_view`, `calibration_edit`, `set_system_time`,
  `admin`, `simulator_settings` (signed in, with the `simulator_settings`
  permission or `send_commands`).
- `editable` is the station's answer for the calling account
  (administrators: always `true`).

| id | section | requires |
| --- | --- | --- |
| `fill_targets` | mission | `send_commands` |
| `auto_zero` | loadcells | `send_commands` + `calibration_edit` |
| `kg50_input`, `kg1000_input`, `mcp_vref` | loadcells | `calibration_edit` |
| `fill_source` | loadcells | `send_commands` |
| `sensor_calibration` | loadcells | `calibration_view` (opens the Calibration page) |
| `gse_config` | sequences | `send_commands` |
| `plumbing_drive` | sequences | `command:RetractPlumbing` |
| `apogee_planner_settings`, `fire_review` | flight | `admin` (fire review: accept/reject, no command) |
| `delete_saved_data` | flight | `admin` (`POST /api/data/delete` and its preview: captures, recordings, simulator runs, fire archive records; no Actions unlock, no command) |
| `apogee_planner_run`, `flight_sim` | flight | `signed_in` + `send_commands` |
| `los_prediction` | flight | `admin` |
| `simulator_weather_sources`, `simulator_manual_weather` | weather | `simulator_settings` (the Weather section: source toggles, provider refresh, fill-system barometer channel, the Simulator run kind, manual entry; [live-prediction.md](../live-prediction.md)) |
| `paired_settings` | network | `admin`, or `calibration_edit`, or `send_commands` |
| `station_clocks` | network | `set_system_time` |
| `proximity_participation` | safety | `signed_in` (this device's own choice) |
| `proximity_settings` | safety | `admin` |
| `station_mode` | mode | `signed_in` + `command:StationMode` |
| `firmware_sim` | mode | `admin` |
| `users_and_permissions` | users | `admin` (accounts, roles, permissions, command lists, calibration access, sign-in, passwords) |
| `station_pairing` | pairing | `admin` (show or enter the one-time pairing code, cancel, unpair) |
| `device_pairing` | pairing | `admin` (pair extra hardware such as the HTFP UI: show a code, cancel, paired devices; [device-pairing.md](../integration/device-pairing.md)) |
| `station_locations` | locations | `admin` (stations, pad, FC launch site, manual rocket position) |
| `sequence_access` | sequence_access | `admin` |
| `physical_panel` | physical_panel | `admin` (panel assignments, press test) |
| `station_power` | power | `admin` (reboot, power off) |

The list describes; it grants nothing. Every write handler keeps its own
check and still refuses an unauthorised write (403). Status and explanation
blocks in a visible section (the proximity lock's status, About safety) are
shown with it; a selectable option the account may not pick inside a setting
it may change is still shown disabled with its reason.

Contract fixtures: `settings-access/viewer`, `settings-access/operator`
(command permission, `Abort` and `StationMode` allowed) and
`settings-access/admin`.
