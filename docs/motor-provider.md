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
| `built_in` | Otherwise: the station's hybrid model with the private motor data files ([motor-data.md](motor-data.md)) | `Built-in model` |

The station runs FlightForge as a **separate program** and never links it. FlightForge, its motors and
its CEA tables are private and are never in this repository, its images or its tests (the tests use a
fake program with invented answers).

When FlightForge is absent or does not answer, the station uses the built-in model **and says so**:
`inactive_reason` names the program path or the problem, e.g. "FlightForge is not installed (no
program at /app/data/flightforge/flightforge)." When FlightForge is installed but a run fails
(timeout, refusal), that prediction is refused with the reason; the station does not switch models
for one run.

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

### The FlightForge station API

`PROGRAM station --data DIR`, one JSON request on its input and one JSON answer line on its output
(FlightForge `docs/station-api.md`). Every request carries `{"api": "flightforge.station",
"version": 1, "op": ...}`; the station refuses an answer of another API or major version and says
which version it needs.

- `describe`: the program version and each motor of the data folder with its file identity (SHA-256
  of `motor.json` and `case.yaml`), its grains and its `grain_default` (null when it names none).
- `predict_burn`: `{motor, grain, fill_kg, tank_c, supercharge_psig, ambient_pa}` gives the summary
  (impulse, burn time, peak thrust), the thrust, tank and chamber curves every 0.05 s, the liquid and
  vapour burn times, and the identity of the motor file it burned.

Each run has the timeout above, is killed when cancelled (the live prediction cancels a run when newer
conditions arrive), and its answer is read up to 8 MiB. Errors name the program and data folder, never
what is in them; FlightForge's own refusal is passed on as one line ("FlightForge refused (input):
oxidizer_mass_kg must be from 1 to 50, not 0.5.").

## Grain

The **Motor grain** setting (`motor_grain`) lists the grains the provider's motor file defines: the
built-in model's `hybrid_motor.json` `grains`, or the FlightForge motor's grains. With FlightForge and
more than one usable motor, the **FlightForge motor** setting (`flightforge_motor`) chooses the motor
folder first.

A prediction uses, in order:

1. the grain an archived fire record names (a saved fire is rerun with what it burned);
2. the Motor grain setting;
3. the motor file's own default (`fire_grain_default` in `hybrid_motor.json`, `grain_default` in a
   FlightForge `motor.json`).

Each must be a grain the motor file defines. With none of them the prediction is **refused**: "No
grain: the motor file hybrid_motor.json has no grain default and the Motor grain setting is not set.
Choose one of ... in Settings > Ground Station > Motor prediction." There is no built-in default grain
any more (the earlier fallback to `cylindrical_preset` is gone; the model fit leaves out a fire with
no grain and no default instead of guessing one).

## Stamps and the mismatch flag

- Every prediction (`Predicted`) carries `provider`, `provider_label`, `motor_file: {name, sha256}`,
  `grain` and `grain_source` (`record`, `setting` or `motor_file_default`).
- Every capture's `details.motor_setup` holds the setup at its start: `{provider, provider_label,
  motor: {name, sha256}, grain, grain_source, refusal}` (from the last provider check and the saved
  settings; it never runs FlightForge).
- A burn report carries `motor_setup` (the capture's stamp, or the setup when it was computed) and
  `predicted_unavailable` (why there is no prediction). When the prediction used another provider,
  motor file, motor file version or grain than the stamp, the report has the warning flag
  `motor_setup_mismatch` with both values, e.g. "The prediction does not use the motor setup of the
  capture: grain star at the capture, round for the prediction."

## API

### `GET /api/station/simulator` (public, read-only)

The one provider the app shows in its sidebar (FlightForge when offered, else Simulator):

```json
{"provider": "flightforge", "inactive_reason": "FlightForge predicts the burns; the built-in model is not used.",
 "label": "FlightForge 0.1.0", "program_version": "0.1.0", "api_version": 1, "capabilities": ["predict_burn"]}
```

`provider` is `flightforge` or `station`. `capabilities` lists what the station does with FlightForge
(burn predictions only so far; FlightForge's own run pages need its worker API, not served here).

### `GET /api/station/motor-prediction` (ViewData)

```json
{"version": 1, "revision": 2,
 "provider": {"id": "built_in", "label": "Built-in model",
              "inactive_reason": "FlightForge is not installed (no program at /app/data/flightforge/flightforge).",
              "program_version": null, "api_version": null, "unavailable": null},
 "settings": [
   {"id": "motor_grain", "label": "Motor grain", "section": "mission", "group": "Motor prediction",
    "type": "select",
    "options": [{"value": "example_star", "label": "example_star", "disabled": false, "reason": null},
                {"value": "example_round", "label": "example_round (the motor file's default)",
                 "disabled": false, "reason": null}],
    "value": "example_star", "default": null, "configured": true, "help": "...",
    "edit_permission": "send_commands", "editable": true,
    "updated_at_ms": 1767225600000, "updated_by": "operator"}],
 "setup": {"provider": "built_in", "provider_label": "Built-in model",
           "motor": {"name": "hybrid_motor.json", "sha256": "..."},
           "grain": "example_star", "grain_source": "setting", "refusal": null}}
```

- `settings` is a generic list: the app renders each entry by its `type` (`select`: the `options`,
  disabled ones with their `reason`). `flightforge_motor` is listed only with FlightForge, before
  `motor_grain`.
- `setup` is what a prediction uses now, or `refusal` says why there is none. The pre-fire checklist
  shows `setup.grain` read-only.

### `PUT /api/station/motor-prediction` (SendCommands)

`{"expected_revision": 2, "values": {"motor_grain": "example_star", "flightforge_motor": null}}`;
`null` clears a setting. A value must be one of the options offered now (422 otherwise, with the
list), 400 for an unknown id, 403 without command permission, 409 when the revision is stale (with
`current`). The reply is the list as `GET` returns it. Each change is a station message and an audit
entry in `motor_prediction_settings.json` beside the station database.
