# Apogee planner, burn report and fire archive

The station turns a target apogee and the day's weather into the two numbers the
fill sequence already uses: the **N2O fill mass target** and the **supercharge
(Supercharge) pressure target** (`config/fill_targets.json`, `nitrous.target_mass_kg`
and `nitrous.target_pressure_psi`). It also measures every burn it sees and keeps the
fires in an archive that the motor model is fitted from.

```
weather provider ──► snapshot (cached) ─┐
.ork import ──► vehicle ────────────────┼─► flight model (Rust port of tools/flight_profile)
fire archive ──► motor fit ─────────────┘         │
                                                  ▼
target apogee ─────────────────────────────► solver ─► plan (fill kg, supercharge psi, band, warnings)
                                                  │
                         operator "Set as fill targets" (confirm, logged)
                                                  ▼
                      fill targets (same save path and validation as a manual edit)
                                                  ▼
                launch capture manifest (details.apogee_plan) ─► post-flight comparison
burn ─► burn report (provisional from telemetry, final with DAQ SD) ─► fire archive (review) ─► fit
```

Nothing here actuates anything. The planner only recommends: it never changes a fill
target, starts a fill or sends a command by itself. The one write is **Set as fill
targets**, an operator action with a confirmation (section 5), and it only sets the two
nitrous targets. Manual Abort is never affected.

## 0. Using it (operator summary)

1. **Weather.** Settings → Flight → Apogee planner. Pick the source: `auto` (fetch the
   Open-Meteo forecast when online weather is enabled, fly the cache when offline, fall
   back to the manual entry), `manual`, `open_meteo` or `cached`. **Fetch forecast**
   pulls winds and temperatures aloft by pressure level, surface pressure, temperature
   and humidity. With the FC on the pad its barometer sets the surface pressure
   (`use_station_pressure`). Every plan says which weather it flew and how old it is.
2. **Test fires.** The motor is fitted from the fire archive's most recent valid fire
   (accepted by an administrator, not excluded, not simulated, a burn detected). To fit
   from other or more fires, tick them under *Motor fit* (`fit_fire_ids`); the fit
   quality per fire (impulse error, thrust and tank RMS) is listed with the plan.
   Records the fit never uses are listed as excluded with the reason
   (`excluded_fires`).
3. **Vehicle.** The default is the team's SWEET_V6 `.ork`. **Import .ork** loads
   another design: masses, CG, geometry, fins, boattail and the recovery devices
   (Cd, size, deploy event and altitude). The planner flies the file's own stored
   OpenRocket simulations and lists OpenRocket's apogee next to the station's
   (*OpenRocket check*), so a bad import shows at once.
4. **Compute.** The plan gives the N2O fill mass and the supercharge pressure for the
   target apogee, the predicted apogee with its 90 % band, the band input by input
   (motor impulse, fill, drag, dry mass, tank, wind, air; each with its share), the apogee per kg, the landing
   point and the 95 % landing zone (also on the Map tab), and every warning (regulator,
   Launch mass window, ullage, rail exit speed, forecast age).
5. **Set as fill targets** (section 5) writes the two numbers into the fill targets
   after a confirmation that shows old → new, the warnings and the plan it came from.

## 1. Flight model engine

**Choice: a Rust port inside the backend** (`shared/flight_predictor/src/flight.rs`).

- The production image (`Dockerfile`, runtime stage `debian:stable-slim`) installs only
  `ca-certificates`. There is no Python and no numpy at run time, and adding them costs
  about 100 MB on the Pi 5 image plus a second runtime to keep patched. A subprocess
  would also need the `tools/` tree, which the image does not copy.
- `tools/flight_profile/flightsim.py` is pure Python (numpy is only used by
  `generate.py` for summaries), so the port is mechanical: USSA-76 atmosphere, WGS-84
  gravity, the OpenRocket component drag build-up, the rail, the weathercocking
  attitude approximation and the measured/scaled motor curve. The port flies boost and
  coast with the same 1 ms step and the same equations; descent drift uses a simpler
  terminal-velocity model under drogue and main (the Python descent adds swing and
  opening shocks, which do not move the landing point by more than a few metres).
- **Agreement is tested.** `tools/flight_profile/planner_reference.py` runs the Python
  model on a set of cases (measured motor, scaled impulses, hot and cold day, wind,
  heavy and light airframes) with gusts off, and writes
  `backend/src/apogee_planner/fixtures/reference_cases.json`. The Rust test flies the
  same cases and must agree on apogee within 0.5 % (rail exit speed, max Mach and time
  to apogee within 1 %). `tests/test_apogee_reference.py` checks that the fixture is
  current.
- A plan needs about 30-60 flights (bisection plus the uncertainty band). One flight to
  apogee is ~30 000 steps; the Rust model does that in a few ms on the workstation and
  well under a second for a whole plan on a Pi 5.

### OpenRocket

- **Import (runtime, no Java):** `POST /api/apogee_planner/ork` accepts an OpenRocket
  `.ork` file. Modern `.ork` files are ZIP archives holding `rocket.ork` XML; older ones
  are gzip'd or plain XML. All three are read (ZIP local headers with stored/deflate
  entries via `flate2`, which the backend already depends on transitively). From the
  XML the importer takes the nose cone (length, shape, radius), body tubes (length,
  radius, thickness), transitions and a boattail (fore/aft radius), trapezoidal fin sets
  (count, root, tip, span, sweep, thickness), inner tubes, couplers, centering rings and
  bulkheads (automatic radii: a ring fits between the tube and the inner tube it
  rings), the motor mount inner tube, mass components, parachutes (canopy and shroud
  lines, as OpenRocket counts them), and component materials (bulk density). Mass and
  CG overrides follow OpenRocket: an override replaces the component's own mass, or,
  with `overridesubcomponentsmass`, the mass of the component and everything inside it
  (an "override adjustment" entry brings the listed parts to the override, at the
  override CG when `overridesubcomponentscg` is set); a stage override without that
  flag is the stage's own mass, added. It computes the CG along the axis, a Barrowman CP
  (nose + fins + transitions, so a boattail moves it forward) and so the static margin
  and CNα, and fills the vehicle parameters (`length`, `diameter`, `nose_length`, fins,
  `boattail_aft_diameter_m`, `dry_mass` without propellant, `cn_alpha`,
  `static_margin`). The imported vehicle replaces the default until it is cleared; the
  plan names its vehicle source.
- **The default vehicle is the team's design.** `tools/flight_profile/vehicle.json` is
  the import of `tools/flight_profile/vehicle/SWEET_V6.ork` (4.387 m x 156 mm, 3 fins,
  boattail to 108 mm, 40.84 kg dry: the stage override, measured, including the
  14.32 kg motor hardware; CG 2.667 m, CP 3.213 m, 3.49 cal); a test imports the file
  and checks vehicle.json against it. The drag build-up applies base drag over the
  boattail's aft area, as OpenRocket does.
- **Cross-check against the stored simulations:** `tools/flight_profile/ork_sims.py`
  flies the six simulations stored in SWEET_V6.ork (each with its own rail, site, wind
  and masses, and the design's HRAP thrust curve rebuilt from the stored series,
  `motors/hrap_design_sweet_v6.csv`) and prints OpenRocket's apogee, peak speed, time to
  apogee, rail-exit speed and peak acceleration next to ours. Ours is 1-2 % lower in
  apogee (our +10 % friction and 0.02 Cd allowance for protuberances, which OpenRocket's
  model of this file does not have; without them ours is 1 % higher), within 0.5 % in
  peak speed and acceleration, and 1-5 % lower in rail-exit speed. These runs set the
  rail friction to zero, as OpenRocket has none.
- **Recovery from the file.** The import reads every parachute and streamer (Cd, or
  OpenRocket's 0.8 for "auto", diameter or strip size, deploy event, altitude and delay).
  The first device deployed at apogee is the drogue, the first deployed at an altitude
  the main; both stay out under the main, as OpenRocket flies them. Their Cd·A on the
  dry mass gives the descent rates (`ork_sims::recovery`): SWEET_V6's reefed canopy
  (1.778 m, Cd 0.55) gives 24.6 m/s at 1500 m AGL and, with the main (3.556 m, Cd 1.4)
  at 457.2 m, 6.8 m/s at the pad — the rates `vehicle.json` carries. An imported file's
  recovery replaces vehicle.json's for plans, flight plans and the loss-of-signal
  estimate; the view shows it (`recovery`: devices, rates, notes).
- **The file's own simulations, flown by the station** (`ork_sims::compare`, the Rust
  port of `ork_sims.py`): each stored simulation's rail, site, uniform wind, masses and
  thrust curve (from its Time/Thrust/Motor mass series), no rail friction, as OpenRocket
  flies it. The view lists them (`openrocket_check`) for the current vehicle, so an
  imported file is checked against its own OpenRocket results on import.
- **The launch rail** (`vehicle.json` `launch`, the one definition the planner, flight
  plans, the LOS prediction, `tools/flight_profile` and the firmware-sim plant all read):
  the 30 ft (9.144 m) rail of the .ork's IREC_STANDARDREPORT and Simulation 1, 5 deg tilt
  towards 60 deg, and `rail_friction` 0.15, the Coulomb coefficient of the rail buttons
  on the aluminium rail (acetal/nylon on anodised aluminium, kinetic 0.1-0.2). On the
  rail the friction force is that coefficient times the load across the rail: the
  weight's cross-rail component (m g sin tilt) plus the aerodynamic normal force of the
  cross-flow (the free flight's qd A CNa, capped at 15 deg), `flight.rs`
  `rail_normal_accel`; liftoff needs thrust above m g (cos tilt + mu sin tilt). Off the
  rail there is no friction.
- **Cross-check (dev machine only):** `tools/flight_profile/openrocket_crosscheck.py`
  runs OpenRocket itself through `orhelper` (JPype + the OpenRocket JAR) and prints
  OpenRocket's apogee next to the in-repo model's for the same `.ork` and motor. It is
  never needed on the station.
- **Trade-off.** Running OpenRocket on the Pi would need a JRE (~200 MB), JPype and
  a headless OpenRocket, minute-scale start-up, and it would still need our motor model
  exported as a RASP `.eng` file. Its drag model is the same component build-up the
  in-repo model already uses (OpenRocket technical documentation ch. 3.4). We keep its
  **data** (the `.ork` geometry and masses) and our **engine**.

## 2. Motor model as a function of fill

**Physics motor (default, setting `motor_model = "physics"`).** The hybrid motor model
(docs/hybrid-motor-model.md; `hybrid.rs`, `hybrid_fit.rs`) burns the fill at the tank
temperature and supercharge for every trial flight: tank blowdown, Dyer injector, the STL
star grain, the CEA chamber and an altitude-dependent nozzle, refitted by the station to its
accepted archive fires, with a learned residual from 3 fires. The plan reports the fit and
its quality (`physics_fit`). The impulse-scaling model below stays as the fallback
(`motor_model = "scaling"`).

**Impulse-scaling motor (fallback).** `shared/flight_predictor/src/motor.rs`, `n2o.rs`.

**Base curve.** The 2026-11-16 fire, re-extracted with the KG50 unloading
(`tools/flight_profile/extract_thrust.py`, section 7): 9.19 kN·s (7.6-10.1), 5.65 s
burn, 5.65 kg GS fill reading at ignition, tank 404 psi at valve open (self-pressurised
blowdown; N2O at about -3 °C by vapour pressure).

**Impulse.** `I = c_eff(P̄) · m_fill`, where `m_fill` is the GS fill reading at ignition
(the quantity the planner sets) and

    c_eff(P̄) = c_ref · (P̄ / P̄_ref)^n

- `P̄` is the mean tank pressure during the liquid phase:
  - self-pressurised: `P̄ = k_cool · P_vap(T_N2O)` with `k_cool = 0.85` (evaporative
    cooling during blowdown; on 11-16 the tank fell from 404 to ~330 psi over the
    liquid phase);
  - supercharged to `P_sc > P_vap`: the N2 partial pressure `P_sc − P_vap` expands
    polytropically (k = 1.2) from the initial ullage to the full tank as the liquid
    drains, so `P̄ = k_cool·P_vap + mean((P_sc − P_vap)·(V_u0/V)^k)`.
- `T_N2O` is the ambient temperature from the weather snapshot (the run tank sits in
  the sun/air for the hold; a manual tank-temperature override exists for when the
  tank is chilled or heated).
- `n` (pressure exponent) has a prior of 0.3 ± 0.2. Injector mass flow goes as
  √ΔP and chamber pressure (so c* and Cf) rises with flow; 0.3 is a middle estimate
  for small N2O hybrids. With one fire it cannot be fitted and is held at the prior.

**Thrust curve.** The measured shape scaled on both axes: the thrust axis by the mass
flow and efficiency ratio `a = (P̄/P̄_ref)^(0.5+n)`, the time axis by `b = (I/I_ref)/a`.
A bigger fill burns longer at the same pressure; a harder supercharge burns harder and
shorter. The propellant mass for the trajectory is `m_fill · (1 + 1/OF)` with OF 5 and
4 % residual, as in `vehicle.json`.

**Achievable fill.** Max fill is the liquid that leaves the minimum ullage (default
15 %) in the run tank (default 15.85 L, measured 967.45 in³, `vehicle.json`
`run_tank_volume_l`) at the warmest expected tank
temperature (forecast + 5 °C), plus the vapour: `m_max = ρ_l·V(1−u) + ρ_v·V·u`
(N2O saturated densities and vapour pressure from the ESDU 91022 correlations, as used
in the hybrid literature). 15 % at 20 °C gives 11.0 kg (10.6 kg liquid + 0.4 kg vapour) and leaves 2.38 L of headspace for the
nitrogen; the planner's cap on a 20 °C day uses 25 °C and is 10.45 kg. (The 12 L assumed before the tank
was measured gave 8.3 kg at 20 °C and 1.8 L.)
The supercharge target must be at or above `P_vap(T)` (lower means no nitrogen is
added) and below the hardware limits in section 4.

**Which fires.** `fit_inputs` gives every valid archive fire: accepted, not excluded,
not simulated, a burn detected, with a fill. The setting `fit_fire_ids` chooses from
that list: null (the default) uses the **most recent valid fire only** (newest
`ignition_ms`; later fires change the motor setup, e.g. supercharging, so older fires
are not mixed in by default); a list uses those ids, and a selected id that is not
usable (pending, rejected, excluded, simulated, no burn or gone) is left out and the
plan says so. The impulse of a fire is the burn report's total thrust: the 1000 kg
thrust cell plus the 50 kg fill cell's unloading (section 7), never one cell alone.
The view lists the usable fires (`available_fires`: id, label, `fire_ms`, fill,
impulse ± σ, tank pressure and ambient at ignition, whether it has a thrust curve,
`most_recent`, and whether the selection uses it) and the records the fit never uses
(`excluded_fires`: id, label, `fire_ms`, `status`, `why` (`simulated`, `no burn
detected`, `pending`, `rejected` or `excluded`), the review `reason`, `reviewed_by`,
`reviewed_ms`, `burn_detected`, `simulated`). `motor_fit.fires[]` carry `fire_ms` too.
Labels are plain ("Test fire"); the time is `fire_ms`, epoch ms in network time (the
clock of `GET /api/network_time`, the header's NETWORK TIME), for the client to show
in local time. The station builds no date or time text for a fire, and the
`apply_preview.basis` text no longer holds the plan's time (`computed_ms` is). The physics fit
reports each fire's quality (`physics_fit.quality`: predicted vs measured impulse, burn
time, thrust and tank-pressure RMS) and the fit's reduced χ².

**Calibration and fit.** Each accepted archive fire gives a point
`(m_fill, P̄, T, I ± σ_I)`. The fit is weighted least squares in log space:
`ln(I/m) = ln c_ref + n·ln(P̄/P̄_ref)`, with the prior on `n` as a pseudo-observation, so
one fire fits `c_ref` only and `n` starts to move once fires span different pressures.
`σ(c_ref)` shrinks as `1/√(Σw)`. Flights add drag information instead (section 5:
`cd_scale`). Every plan records the fit it used (fire ids, `c_ref`, `n`, σ) so the UI
can show how predictions changed between fits.

**Uncertainty.** The impulse σ for a plan is

    σ_I/I = √(σ_c² + (0.10·|ln(m/m_ref)|)² + (σ_n·ln(P̄/P̄_ref))²)

— the fit, plus extrapolation in fill mass and pressure away from the fires. With the
single 11-16 fire σ_c ≈ 10 % (its 7.6-10.1 kN·s range taken as ±1.4σ). The KG50
calibration is unverified (docs/loadcell-investigation-2026-11.md), so the fire's
"5.65 kg" is a GS reading, not a verified mass; the fit is in GS-reading kg and is only
valid while the fill cell calibration is unchanged. A recalibration should be followed
by re-reviewing the archive.

## 3. Weather plugin

`shared/flight_predictor/src/weather.rs (fetch: backend/src/apogee_planner/open_meteo.rs)`. A `WeatherSnapshot` holds surface temperature,
pressure, wind speed/direction and gusts, winds aloft as `(height AGL, speed, from)`
levels, temperatures aloft, the provider, its request (what was sent), the valid time
and the fetch time.

Providers:

| Provider | Network | Notes |
|---|---|---|
| `manual` (default) | none | Operator enters surface temperature, pressure (or "standard"), relative humidity, wind, gusts and an optional wind at 1 km/3 km. |
| `open_meteo` | HTTPS GET `api.open-meteo.com/v1/forecast` | Free, no key. Off until an administrator enables "online weather". Flies the cached forecast. Every fetch (Fetch, `auto`, in flight) also needs the station's *Weather provider* source on (Settings › Ground Station › Weather, [live-prediction.md](live-prediction.md)); off, the station fetches nothing (409). |
| `cached` | none | The last fetched snapshot, with its age. |
| `auto` | as `open_meteo` | Before a compute, refreshes a forecast that is missing or older than 30 min (online weather on). Flies the cache up to 12 h old, else the manual entry. In flight (also with `open_meteo`) the loss-of-signal estimate refreshes a forecast older than 10 min, at most every 5 min (docs/flight-plans.md, "In-flight data"). |
| FC barometer | none | Not a source of its own: with `use_station_pressure` (default on), a fresh (< 2 min) BAROMETER_DATA pressure from the FC while the vehicle is on the pad (Startup..Armed) replaces the surface pressure. An explicit manual pressure wins. The FC's temperature is never used (it is the AV bay's). |

**Offline fallback.** Whatever the source, the plan never fails for want of weather: no
cache → the manual entry; a failed fetch → the cache (the plan names the failure); with
`auto` a cache older than 12 h → the manual entry. Each case adds a warning. The cache
is kept on disk (`<data>/apogee_planner/weather_cache.json`) and survives restarts, so a
forecast fetched in town is there at the field.

**Rate limits.** One request at a time; a **Fetch** within 60 s of the last request
returns the cache without a request; the `auto` refresh waits 30 min between attempts,
failed ones included; the in-flight refresh 5 min. Open-Meteo's free tier allows 10 000 requests a day.

**Privacy.** The Open-Meteo request carries only the launch site rounded to 0.01°
(~1 km), its altitude (`elevation`, so `surface_pressure` is the pressure at the
site, as FlightForge asks: [launch-weather.md](launch-weather.md)), the hourly
variables and `forecast_days`. No key, no station name, no user,
a generic `User-Agent`. The settings page shows the exact URL before it is enabled and
every snapshot stores the URL it came from. The site comes from the station's launch
site setting (`LAUNCH_SITE`, falling back to the FC's compiled site).

**Parsing.** Hourly `temperature_2m`, `relative_humidity_2m`, `surface_pressure`, `wind_speed_10m`,
`wind_direction_10m`, `wind_gusts_10m`, and at 1000-500 hPa `temperature`,
`wind_speed`, `wind_direction`, `geopotential_height` (`wind_speed_unit=ms`,
`timezone=GMT`). The hour nearest the planned launch time is used; pressure levels below
the site are dropped and heights converted to AGL. Tests use a recorded response
(`fixtures/open_meteo_20261122.json`); there is no network in any test.

**Use in the flight model.** The atmosphere is the USSA-76 lapse profile with one
temperature offset and a sea-level pressure solved so the model reproduces the observed
surface pressure. The offset is the **column's**: the height-weighted mean of
(observed − standard) at the surface and at every forecast level up to 4 km AGL (the
surface alone with manual weather), so a morning inversion or a warm layer aloft counts.
**Humidity** adds the virtual-temperature excess at the surface (Magnus vapour
pressure; about +4 K, −1.3 % density, at 30 °C and 90 %). Wind is the
surface wind with the 1/7 power law up to the first aloft level, then linear
interpolation between levels (direction by vector components). Gusts are applied as a
±σ case in the band, not as random noise, so a plan is deterministic. The surface
temperature drives `P_vap` and the max fill.

**Field use.** With no internet the station uses manual entry or the cached forecast;
the plan shows the weather's age and source and warns when a forecast is more than 6 h
old or the valid time is more than 3 h from the planned launch.

## 4. Solver

`backend/src/apogee_planner/solver.rs`.

**Policy: fill first, then pressure.** The supercharge target is held at the planner's
nominal (default: the current `nitrous.target_pressure_psi`, clamped to the limits) and
the fill mass is solved by bisection on apogee(m). Only if the target needs more than
the maximum fill does the solver raise the supercharge (bisection on pressure at max
fill) up to the pressure limit; only if the target is below the minimum-fill apogee
does it lower the supercharge toward no supercharge. Rationale: fill mass is the
quantity the station measures and cuts off precisely, pressure changes move the motor
furthest from the one fire we have (largest model uncertainty), and keeping the
nominal pressure keeps the burn the team has seen.

**Limits.**

- Max fill: ullage rule above, and the station's own limit (the fill target never above
  the max fill at the warm-case temperature).
- **Launch mass window** (GSE `launch_mass_min_kg`..`launch_mass_max_kg`, 4..9 kg): the
  fill is planned at least `gse.fill_tolerance_kg` inside it (the cutoff lands within
  that of the target), so a recommended fill can always launch. `limits.fill_limit_sources`
  names each bound.
- Min fill: planner setting, default 3.0 kg (the 2026-10-31 fire burned with 4 kg; below
  ~3 kg the liquid phase is too short for a stable burn on this injector), and the
  window's bottom.
- **Regulators** (`limits.regulators`): N2 and N2O have separate regulators. The plan's
  tank pressure target (the nitrous `target_pressure_psi`) is never above the regulator
  that caps it, chosen by the station's **supercharge rule**
  (`station_parameters::supply_warnings::tank_rule`, the same rule and words as the
  station's supply warnings, [backend/station-parameters.md](backend/station-parameters.md)):
  - **supercharged** (GSE Supercharge configured: a maximum added nitrogen mass is set;
    `limits.regulators.supercharge` `true`): the tank is raised by nitrogen, so the **N2
    regulator set pressure** (default 1000 psi) caps it;
  - **not supercharged** (Supercharge off, the GSE default; `supercharge` `false`): the
    tank reaches at most the **N2O regulator set pressure** (default 750 psi) and the N2O
    vapour pressure, so the N2O regulator caps it (the limit sources say so);
  - **not known** (`supercharge` `null`, e.g. on an RRLS): the N2 regulator, as the
    station assumes.

  When the regulator is the binding limit the plan says so instead of proposing more. An
  N2O regulator set below the N2O vapour pressure in the run tank also warns that the fill
  stalls before the planned mass. The values come from one function,
  `apogee_planner::regulators`, which reads the station parameters (Settings > Ground
  Station, `n2_regulator_set_psi`, `n2o_regulator_set_psi`; the N2 value is
  `station_parameters::n2_supply_psi`, the regulator never above the N2 bottle), with
  `limits.regulators.source` "station parameters", and the supercharge state from the GSE
  settings (`supply_warnings::supercharge`). They are part of the plan's inputs hash:
  changing a regulator or switching Supercharge makes a computed plan stale, and "Set as
  fill targets" is refused with the old and new values until the plan is computed again.
  The apply preview's `supply_warnings` lists the station's own supply warning (word for
  word, from `station_parameters::supply_warnings`, with the station's current supercharge
  state) that the plan's nitrous pressure target would raise; like every supply warning it
  informs and never refuses.
- Max supercharge pressure: the lowest of the planner's MEOP setting (default 750 psi),
  `gse.pressure_ceiling_psi − gse.turbocharge_pressure_deadband_psi` when set (the
  Supercharge controller refuses a target at or above the ceiling), and
  `gse.overpressure_relief_psi − 50 psi`. A warning is raised if the warm-case vapour
  pressure plus the nitrogen partial pressure exceeds MEOP.
- Fill target tolerance: the plan rounds the fill to 0.05 kg, inside the
  `gse.fill_tolerance_kg` band the cutoff lands in.

**Unreachable targets.** If the target needs more than max fill at max pressure the plan
is marked `unreachable_high` with the maximum achievable apogee (its band too) and
proposes max fill and max pressure only as information; Apply is disabled. Likewise
`unreachable_low` for targets below the minimum-fill apogee.

**Outputs.** Fill mass, supercharge pressure, predicted apogee (nominal and the 90 % band
from the input-uncertainty table), rail exit speed (warning below
30.5 m/s, the IREC/SA Cup minimum), max Mach, time to apogee, burnout time, landing
drift distance and bearing, the fill needed at ±1σ impulse, the limits that applied
and every warning.

**Band.** The flight predictor's band (docs/flight-predictor.md, "Apogee band"): a
90 % interval from the input-uncertainty table (motor impulse from the motor model,
fill cutoff ±`gse.fill_tolerance_kg` and the fill reading, N₂O temperature, tank
pressure, drag, dry mass, wind, air temperature and pressure; the drag σ from the
flight calibrations, the weather σ from the forecast's lead time and gusts),
propagated through the flight at ±1.645σ per input and a Monte Carlo over that
response; inputs independent, never stacked worst-case. `apogee_band_m` is the
interval, `apogee_band_confidence` its confidence (0.9), `apogee_sigma_m` the 1σ and
`apogee_band` the full band (`contributors` with `source` and `share`). Each input is
also reported in `sensitivity` (`factor` (the input's key), `label`,
`minus_apogee_m`, `plus_apogee_m` at ∓1σ, `sigma_m`, `share`), largest share first,
with `apogee_per_kg_m`. With one fire the motor impulse is about 95 % of the
variance; the rest is drag, fill and dry mass (docs/flight-predictor.md, "Study").
The applied plan's capture details and the post-flight comparison carry
`apogee_band_confidence` / `band_confidence`. Before this the band was ±1σ of
impulse, wind, temperature and fill only.

**Wind.** The flight is the 6-DOF-attitude port of `flightsim.py`: the rocket leaves the
rail (30 ft, 5° towards 60°) and weathercocks into the relative wind through its
restoring moment, through the whole profile (surface power law to 10 m, then the
forecast levels interpolated by components). A 9 m/s wind from the rail's azimuth costs
about 25 m of apogee at 6 kg; the descent drifts with the profile under drogue and main.

**Landing zone.** Every plan is also flown as a stored flight plan
(docs/flight-plans.md) with `landing_samples` Monte Carlo flights (default 50; wind
speed and direction, impulse, fill cutoff, air temperature, drag, descent rates, main
deployment altitude ±15 m and drogue delay ±0.4 s). The plan's `landing_zone` holds that
flight plan's id (its trajectory, altitude profile, map overlay and exports), the
nominal landing point and the 95 % landing ellipse. About 0.15 s on a Pi 5 for 50
samples. The watch shows the applied plan's landing as the `landing_planned` target
until the rocket lands.

## 5. Approval flow

- Settings → Mission → Apogee planner. An administrator sets the target apogee (ft or
  m AGL), the weather source, online weather opt-in, manual weather, tank and limit
  parameters, and imports a `.ork`. Anyone who may send commands can press **Compute**.
  The settings live in `<data>/apogee_planner/settings.json` with a `version`. Settings
  from before version 1 that still hold the assumed 12 L tank volume (the old default;
  no measured volume existed then) are moved to the measured 15.85 L at startup and
  written back; any other stored volume is the administrator's and is kept.
- The plan shows fill mass, supercharge pressure, the apogee band, warnings, the weather
  used and its age, the vehicle and motor-fit sources.
- **Set as fill targets** opens a confirm dialog built from the view's `apply_preview`:
  old → new for both nitrous targets, every plan warning, the station supply warning the
  new nitrous pressure target would raise (`supply_warnings`), and the plan it came from
  (`basis`: id, time, who computed it, target, weather source, vehicle, motor fit). The
  button follows the same app gate as editing the fill targets by hand: permission to
  send commands and, outside a quiet ground phase (a sequence running, the vehicle
  aborted, Launch or flight, or no phase reported yet), the Actions unlock; the reason
  names which ("A sequence is running: enable Actions to change the fill targets, as
  for a manual edit."). The station side of an apply is `apply_refusal` below, not the
  manual save's quiet-ground check (docs/backend/settings-access.md).
  On confirm,
  `POST /api/apogee_planner/apply {plan_id}` writes the two targets through
  `crate::web::save_fill_targets` — the same function the manual
  `POST /api/fill_targets` uses (operator admission claim, permission, canonicalisation,
  atomic save, broadcast). Nothing else changes: the fill is not started. It refuses (409),
  never clamping, when:
  - the plan's tank pressure target is above the regulator that caps it now (the
    supercharge rule above; the reason is the station's warning text, e.g. "The plan's
    tank pressure target 905 psi is above the N2 regulator set pressure 800 psi; it
    can't be reached (the tank is supercharged with nitrogen, so the N2 regulator caps
    it). Raise the regulator setting and compute again, or set the targets by hand.");
  - Supercharge was switched on or off since the plan was computed ("Supercharge was
    switched since this plan was computed (tank not supercharged -> supercharged)");
  - either regulator set pressure changed since the plan was computed (the reason names
    the old and new values);
  - the plan's fill ± the fill tolerance is outside the Launch mass window now;
  - the station mode is Test fire or Testing (no flight to plan; the planner still
    computes there so archived burns can be studied);
  - the flight state is not Idle or PreFill, or a GSE fill/supercharge session is
    active (mid-fill or later);
  - the plan is unreachable, stale (older than 30 min) or computed from different
    settings than the current ones.
- Every apply is logged: a message row ("Apogee plan applied by X: ...") and a JSON line
  in `<data>/apogee_planner/applied.jsonl` with who, when, the full plan and its inputs.
- The last applied plan goes into the next launch capture's manifest
  (`details.apogee_plan`) and into the fire archive record of that burn.
- **After a flight** the station records the flight for the model learning
  (docs/model-learning.md, pending review); an accepted learned version refines the
  motor's condition dependence, the drag against Mach (it replaces the drag scale
  below), the recovery and the landing dispersion, and plans flown with it carry
  `learned_model`.
- The planner also shows predicted vs actual apogee (FC apogee if
  reported, else the GS flight maxima). "Add calibration point" solves the `cd_scale`
  that makes the model hit the actual apogee with the plan's weather, fill and supercharge
  (the motor from the current fit), and stores it; the planner uses the mean `cd_scale` of
  the stored flight points. A flight has no stand load cells, so the drag scale absorbs
  any motor error of that flight too; a fire archived from the same fill (static fire or
  IGT) separates the two.

**What the numbers say today.** With the corrected 9.19 kN·s fire and the pressure
exponent prior (n = 0.3), a 20 °C day with the nominal 750 psi supercharge reaches
10,000 ft with about 6.2 kg (band ±630 m, from the single fire's 10 % impulse
uncertainty, extrapolation to a warmer, harder-pressurised tank, and the weather), well
under the 10.45 kg max fill. With the measured 15.85 L tank that fill leaves about 63 % ullage
(10.0 L of nitrogen and vapour, against 46 % / 5.5 L for 6.0 kg in the 12 L tank assumed
before), so the nitrogen pad holds its pressure longer: the volume alone takes the fill
from 6.0 to 5.95 kg, and the 8.6 kg tank estimate
(33.2 kg dry instead of 31.6) adds the rest. On the SWEET_V6 vehicle (40.84 kg dry,
measured, with a boattail) the same 10,000 ft plan on a 20 °C day needs 7.15 kg (band
2345-3775 m); the measured motor as fired (5.65 kg) reaches about 1,515 m. The
pre-correction 7.05 kN·s curve could not reach 10k ft; the planner handles an
unreachable target (it reports the reach and disables Apply), and that path is tested.

## 6. Sim link

`GET /api/apogee_planner/sim_environment` returns the snapshot the plan used as

```json
{"environment": {"ambient_temp_c": 18.0, "surface_pressure_pa": 91000.0,
  "wind_mps": 4.0, "wind_from_deg": 300.0, "gust_sigma_mps": 1.0,
  "winds_aloft": [{"h_agl_m": 1000.0, "speed_mps": 8.0, "from_deg": 290.0}]},
 "fill": {"nitrous_target_mass_kg": 6.4, "nitrous_target_pressure_psi": 700.0},
 "source": "open_meteo", "valid_time_ms": 0, "fetched_ms": 0}
```

The response also carries `firmware_sim_conditions` (`ambient_c`, `wind_mps`,
`wind_from_deg`, `gust_mps`, clamped to the sim's ranges): the plant `conditions` of the
firmware simulation's control file (`backend/src/firmware_sim_mode.rs`). On a station
running simulated firmware, an administrator can press **Rehearse in firmware sim**
(`POST /api/apogee_planner/sim_environment/apply`): the planner writes those conditions
into the run's `control.json`, keeping its other sections, so the planned fill is
rehearsed at the plan's ambient temperature and wind. It is refused (409) on a hardware
station. Winds aloft are not part of the sim's conditions yet.

## 7. Thrust from the stand load cells

The rocket hangs from the 50 kg fill cell (KG50). Thrust first unloads KG50; once it
exceeds the hanging weight the rocket lifts, closes the gap and presses the 1000 kg
thrust cell (KG1000). With `R(t)` the KG50 reading, `R_pre` its value just before
ignition, `R_post` its settled value after the burn and `F(t)` the KG1000 reading in kg:

    thrust(t) = g · (F(t) + (R_pre − R(t)) − burned(t)),   burned(t) = (R_pre − R_post) · impulse fraction(t)

- This holds on both sides of lift-off (hanging: F = 0 and KG50 reads m(t) − T/g;
  lifted: KG50 at its zero-load value and KG1000 reads T/g − m(t)). Only KG50
  *differences* enter, so its tare convention does not matter, but its slope does.
- **Gap-closing transient:** between KG50 reaching its zero-load plateau and KG1000
  taking load neither cell carries the rocket; flagged and bridged (its net impulse is
  ~0, the momentum gained in the gap is returned at contact).
- **Drop-back:** at tail-off the rocket settles back onto KG50; the vapour tail is then
  visible only as KG50 returning to `R_post`. An impact spike, if present, is flagged
  and median-filtered.
- On 2026-11-16: R_pre 5.65, plateau −38.23, R_post −6.56 kg (recorded slope). The KG50
  term adds 2.09 kN·s: 9.19 kN·s total vs 7.11 from KG1000 alone. KG50 spikes during the
  burn match the supply-dip signature and are removed; the pre-burn value was taken
  during the 11 V sag. With the earlier 12 915 kg/V KG50 fit the total is 8.27 kN·s.
- The 2026-10-31 fire: KG50 sat on a flat −17.5 kg plateau (lifted) from 1 to 4.5 s while
  KG1000 never responded, so thrust above the hanging weight is unknown. It is archived
  as a lower bound only and excluded from the fit.

## 8. Burn report (automatic, after every burn)

`backend/src/burn_report/`. Runs in HITL, integrated ground test and test fire modes
(and Normal, for a flight burn the DAQ sees on the pad).

1. When a launch / ground-test / HITL capture closes, a **provisional** report is
   computed at once from the GS telemetry in the capture (`LOADCELL_WEIGHT_KG`,
   `LOADCELL_50_WEIGHT_KG`, tank PT, chamber PT, valve states).
2. The DAQ SD `/LAUNCH` file (opened at Launch acceptance, to T+20 s) is fetched as soon
   as the station is in a safe state (Idle, Landed, Recovery), in these modes too, and
   ahead of the low-priority lead-up fetch.
3. When it arrives the report is recomputed as **final** from the merged series: both
   sources aligned on network time, the DAQ SD rows preferred for the load cells (full
   rate, lossless), gaps filled from whichever source has data, provenance kept per
   sample. An HTFP launch file uploaded to the capture
   ([external board SD format](integration/external-board-sd-format.md)) also makes it
   final; its load cells come after the DAQ's and before the telemetry
   (`coverage.htfp_sd`, `htfp_rows`). Any board's file can be uploaded from Recordings ›
   Board SD files and is matched to the fire by itself.
3a. **One tank PT per fire** (`tank_pressure_source`): the Valve Board PT when present
   and healthy (no F/S/I sensor fault report, not railed, not floating before T0, not
   flat), else the HTFP's; never summed or averaged; the same rule as live
   ([external board SD format](integration/external-board-sd-format.md) section 6). The
   other is `tank_secondary_curve`; the choice and its reason are in
   `tank_pressure_source` and in the capture manifest's `details.tank_pressure_source`.
3b. **One chamber PT per fire** (`chamber_pressure_source`): the DAQ chamber PT when
   present and healthy (not over range, a pressure rise in the burn), else the HTFP's
   PT in its `chamber` pressure role; never summed or averaged; the same rule as live
   ([external board SD format](integration/external-board-sd-format.md) section 6.1).
   `chamber`, `chamber_curve` and the chamber flags come from the chosen PT; the other
   is `chamber_secondary_curve`; the choice and its reason are in
   `chamber_pressure_source` and in the capture manifest's
   `details.chamber_pressure_source`.
3c. **HTFP only (no DAQ, no flight computer).** The HTFP's live stream (`HTFP_LIVE`,
   [HTFP live ingest](integration/htfp-live-ingest.md)) is read too: its load cells as
   the lowest-priority source (DAQ SD, then HTFP SD, then the DAQ's telemetry, then the
   HTFP live stream, each filling only what the ones before leave uncovered), its PT as
   the HTFP tank or chamber trace. So a fire with the DAQ absent gets a **provisional**
   report from the live stream alone (`coverage.htfp_live`, `htfp_live_rows`), live 40 s
   after the capture starts and saved with the capture; the HTFP SD launch file
   replaces every live HTFP row once merged and makes it **final**. Rows the HTFP
   chamber PT was fed into the DAQ chamber channel by the earlier live feed (TEMPORARY,
   `htfp_chamber_feed`; recorded with `payload_json` `{"fed_from":"HTFP"}`) are never
   read as the DAQ's; the HTFP chamber trace is used directly. Live, the UI shows the
   HTFP chamber PT for a silent DAQ channel by the layout's `stand_ins` (nothing
   recorded). **No calibrated
   KG50** (`kg50_absent` in the live batches or the SD file, or simply no KG50 samples):
   the ignition is the main-valve opening (with KG1000 data around it) or the KG1000
   rise, the thrust is g·KG1000 with the usual post-burn KG1000 baseline, the report
   says `kg50_absent: true` (flag `kg50_absent`, with why), and the fill reading,
   propellant consumed, Isp, O/F, `environment.fill_kg` and the model prediction are
   left out (never estimated). `trace_sources` names each trace's sources, in this
   order: `daq_sd`, `htfp_sd`, `daq_telemetry` / `valve_board_telemetry`,
   `htfp_live` (`kg1000`, `kg50`, and the chosen `tank` and `chamber` PT).
4. Outputs: total impulse, burn time (5 % of peak), peak and average thrust, the curve,
   propellant consumed (fill reading at ignition minus after), effective Isp, chamber
   pressure stats if the chamber PT is valid, uncertainty, and quality flags (KG1000
   clamp/open lead, supply-dip signatures, missing samples, gap-closing transient,
   source coverage). Saved into the capture folder as `burn_report.json` and
   `burn_thrust.csv`, announced with a notification, and fed into the fire archive as a
   pending record.
5. Data from a simulated source is marked `simulated` and excluded from the fit by
   default: the capture's provenance (`firmware_sim`, `internal_flight_sim`; the sim
   switches when the capture opened). The operating mode never is: a HITL, test fire or
   integrated ground test fire on hardware is a real report and a real fire. Reports
   and fire records saved before 2026-12-05 were also marked simulated in HITL mode;
   the station reads them as real when their capture's manifest says `provenance:
   "hardware"` (an unreviewed fire record also drops the default fit exclusion that
   came with the mark, unless an `*_over_range` flag keeps it), without rewriting the
   stored files. A capture recorded before provenance was kept keeps the stored flag.
6. **Predicted vs measured** (docs/hybrid-motor-model.md section 7): every report keeps the
   ox tank trace (`tank_curve`, 0.1 s medians, psig) and, when the chamber PT read, the
   chamber trace (`chamber_curve`). It also carries `predicted`, the calibrated hybrid
   motor's thrust, tank and chamber curves (every 0.05 s) for the report's fill reading
   and ignition tank pressure, so a client can overlay the model on the measurement.
   The fire archive stores the tank trace as `tank.csv`; the motor fit uses it. No
   frontend view draws the overlay yet.

7. **Computed motor data.** Besides the impulse, burn time, peak and average thrust and
   the chamber peak and mean, every report carries `tank_psi_max` (the highest ox tank
   pressure from 1.5 s before ignition to the end of the burn, 0.1 s medians),
   `environment` (fill and tank pressure at ignition, the N2O temperature — measured, else
   the saturation temperature of the ignition tank pressure, `n2o_temp_source` — and the
   ambient temperature and pressure from the applied plan's weather when the capture
   had one) and `phases` (section 8.1). The motor review (`GET /api/flight_review/...`,
   the dashboard's Motor & flight tab) serves the report as it is, and its exports add
   the phase rows and a "liquid → vapour" marker on the charts.

### 8.1 Burn phases: liquid burn and vapour tail

`backend/src/burn_report/phases.rs` (pure; the offline review runs the same file).
A self-pressurised N2O tank holds its pressure while liquid is left: the liquid boils
to replace what flows out and the pressure sags slowly. When the liquid runs out the
tank holds only vapour, which expands as it flows: the pressure decay steepens several
fold (the knee), the oxidiser flow falls, and the chamber pressure and the thrust drop to
a decaying vapour tail.

**Method.** On each channel (tank PT, chamber PT, thrust; 0.1 s / 0.05 s report curves,
median-of-3/5 cleaned) a continuous two-segment least-squares fit (a hinge, break
searched every 0.01 s) over a window from ignition + 0.3 s (chamber and thrust: after
their startup peak) to where the channel has fallen to a calibrated fraction of its
liquid-phase level. A knee counts when the slope after it is at least 2× the slope
before (both falling) and the hinge removes at least 60 % of a straight line's squared
residual. The tank's knee is the reference (every fire has the tank PT); a chamber or
thrust knee within 0.35 s of it agrees and enters a weighted mean (weight: fit gain; thrust
×0.6); a disagreeing one is reported and left out. Without a tank knee the chamber's,
else the thrust's, is the transition. σ = the spread of the agreeing knees, at least
0.10 s (the leave-one-out error below).

| Value | Definition |
|---|---|
| `ignition_s` | thrust at 5 % of its peak, or chamber pressure 20 % of its rise, whichever first |
| `liquid_start_s` | thrust (else chamber) reaches 80 % of its liquid-phase median: the startup transient is over |
| `transition_s` ± `transition_sigma_s` | the liquid runs out (the knee) |
| `burnout_s` | thrust (else chamber pressure above its baseline) last at 5 % of its peak; ignition to burnout is the report's burn time |
| `tank_empty_s` | the tank falls below 5 psig (or 2 % of its start): the vapour flow ends |
| `total_burn_s`, `liquid_burn_s`, `vapor_burn_s` | burnout − ignition, transition − ignition, burnout − transition |
| `liquid_impulse_ns`, `vapor_impulse_ns`, `liquid_impulse_fraction` | the thrust curve integrated up to and after the transition |
| `liquid_avg_thrust_n`, `vapor_avg_thrust_n` | phase impulse / phase duration |
| `tank_psi_at_transition` | the tank pressure at the knee |
| `confidence` (0-1), `confidence_label` | tank knee 0.45-0.65 by its sharpness, +0.15 per agreeing channel, −0.15 per disagreeing one; without a tank knee chamber 0.45, thrust 0.35; `high` ≥ 0.75, `medium` ≥ 0.5, `low`, `none` (no transition) |
| `channels`, `evidence`, `notes` | the channels present; per channel the knee, slopes before/after, fit gain, window, whether used and why not; what was missing |
| `markers` | `{t_s, label, kind}` for ignition, liquid start, transition, burnout, tank empty: a client draws them on the burn's charts as they are |
| `detector_version` | bumped whenever a detected value can change (archived fires are recomputed) |

Missing channels: without a chamber PT the transition rests on the tank (and the thrust)
and the notes say so; without trusted thrust (the 10-31 fire's KG1000 never took load:
`kg1000_no_load`) there is no impulse split and burnout comes from the chamber pressure;
with the tank alone there is no burnout; with nothing, no phases.

**Calibration on the recorded fires.** The station holds two hot fires (the GS Pi's
recordings were checked: the others are cold-flow or bench sessions):
2026-10-31 (tank and chamber PTs, no thrust) and 2026-11-16 (tank PT and thrust, chamber
PT disconnected), committed as `burn_report/fixtures/fire_2026{1031,1116}_window.csv`.
The marked transitions are the analyses' own: 10-31 5.46 s (the seed's "liquid phase about
5.3 s" from the chamber rise at 0.16 s), 11-16 2.80 s (the 11-16 provenance's tank-pressure
knee at 2.7 s on a time base 0.1 s after the valve). Each channel's window fraction is the
middle of the widest run of values (0.20-0.80) whose knee is valid and within 0.20 s of
the mark on every fire that has the channel: tank 0.40 (0.30-0.50 work on both fires),
chamber 0.30 (10-31 only), thrust no value works on 11-16 (its liquid-phase thrust decays
steadily), so it keeps the uncalibrated 0.50 and corroborates only. Leave-one-out
(`phases_tests.rs`, `-- --nocapture` prints the tables):

| Held out | Fractions from the other fire | Transition | Marked | Error |
|---|---|---|---|---|
| 2026-10-31 | tank 0.50, chamber 0.50 (uncalibrated) | 5.61 s | 5.46 s | +0.15 s |
| 2026-11-16 | tank 0.40, chamber 0.30 | 2.83 s | 2.80 s | +0.03 s |

With the calibration on both (the defaults), detector version 1:

| Fire | Channels | Ignition | Transition | Error | Burnout | Tank empty | Liquid / vapour | Impulse liquid / vapour | Confidence |
|---|---|---|---|---|---|---|---|---|---|
| 2026-10-31 | tank (knee 5.61 s, slope −20 → −128 psi/s) + chamber (knee 5.45 s) | 0.15 s | 5.54 ± 0.11 s | +0.08 s | 6.05 s (chamber) | 8.75 s | 5.39 / 0.52 s | — (no thrust) | 0.80 high |
| 2026-11-16 | tank (knee 2.83 s, −34 → −149 psi/s); thrust shows no knee | 0.15 s | 2.83 ± 0.10 s | +0.03 s | 5.90 s | 7.15 s | 2.68 / 3.07 s | 6531 / 2568 N·s (72 % liquid); average 2437 / 836 N | 0.65 medium |

Two fires on two injector configurations (about 0.7 and 2 kg/s of ox) are little: the
0.10 s σ floor and the tolerances say so, and the calibration should be repeated
(`calibrate` in `phases_tests.rs`) as fires are added; a change of the defaults bumps
`DETECTOR_VERSION`.

**Synthetic burns** (a tank sagging linearly while liquid is left, then blowing down
exponentially; chamber pressure following the tank and dropping to 45 % at the
transition; thrust proportional; 1.5-5.5 s of liquid, 400 and 750 psig, 0-1 % noise):
transition error −0.04 to −0.11 s (the hinge sits slightly early on a pure exponential
tail; the real fires' gradual knees do not show it), burnout within 0.17 s, liquid impulse
within 7 % (the 1.5 s burns; under 2.5 % from 2.7 s), all `high`. With 2-3 % noise and
spikes the transition stays within 0.2 s. Missing channels: tank + thrust 0.80 (high),
tank alone 0.65, chamber alone 0.45, thrust alone 0.35, all within 0.15 s.

**Implementation notes** (`backend/src/burn_report.rs`, `burn_report/thrust.rs`,
`burn_report/merge.rs`, `burn_report/store.rs`, `burn_report/capture_inputs.rs`):

- The live provisional report is computed 40 s after a Launch/HITL capture starts (or
  when it ends, if sooner) from the station's recent telemetry cache; the saved
  provisional report is recomputed from the capture's `recording.db` when it is
  materialized; the final report when a DAQ launch file is attached
  (`recording_store::board_sd::offer_file` queues the folder). A final report is
  never replaced by a provisional one; an unchanged recompute raises no second
  notification. After a restart, captures with a DAQ or HTFP file but no final report
  are recomputed.
- The ignition reference is the first VB `VALVE_STATE` main-valve open with load-cell
  data around it, else the first clear KG50 unloading (3 kg below its 3 s median) or
  KG1000 load, minus 0.15 s.
- DAQ SD rows used: the load cells (`kg1000_network`, `kg1000_v`, v5 `kg1000_p5_v`;
  `kg50_network`, `kg50_v`, v5 `kg50_p6_v`) and the chamber PT
  (`chamber_pressure_raw_volts_psi`, `chamber_pressure_v`) at the full ADC rate,
  preferred over telemetry, and `valve_pressure_psi` (the VB tank PT relayed; the
  station's own VB telemetry is preferred, the DAQ copy fills its holes and the other
  way round). Network-time rows only (see "Clock alignment" in section 9.1). For the
  DAQ's volts records (`*_v`, `v=ovr`) the `value` column is the over-range flag
  (`1` / `-1` give the ±inf marker) and the reading is `calibrated_value`; for the
  others `value` else `calibrated_value`. The v5 inputs `kg1000_p5_v` and `kg50_p6_v`
  carry volts only: they are converted with the capture's own station calibration,
  fitted from the recorded `KG1000`/`KG50` volts and the `LOADCELL_WEIGHT_KG` /
  `LOADCELL_50_WEIGHT_KG` rows made from them at the same source timestamp (linear,
  max residual 0.05 kg + 0.1 % of the span, at least 20 pairs and 1 kg of span);
  without such a fit they are left out and flagged `sd_volts_uncalibrated`. Station
  rows use `source_timestamp_ms` when present. Repeats of one source at one timestamp
  (a lead-up file overlapping its launch file) are kept once. The preferred source
  covers a stretch when its neighbouring samples are within four times its own
  median spacing (at least 10 ms, at most 250 ms); the other source fills the rest,
  so a 1 kHz SD file's dropped writes are filled from the 50 Hz radio rows.
- KG1000 readings count up to the rated load of their cell: station parameter
  `kg1000_rated_kg` for the DAQ's cell (SD file and telemetry), `htfp_kg1000_rated_kg`
  for the HTFP's (SD file and live stream), both 1000 kg by default (Settings > Ground
  Station, load cells; docs/backend/station-parameters.md). Before, every reading from
  600 kg up was dropped. A reading above the rating is not trusted and is dropped like
  a rail (below). When readings stay above the rating, at least 4 in a row and not
  pinned at one value, the load held there: the flag `kg1000_above_rating` says how
  many, the highest and the first time; inside the burn it is `bad` and the total
  impulse and peak thrust are lower bounds (`impulse_lower_bound`, so the fire stays
  out of the motor fit). A shorter burst above the rating is a spike, and a stretch
  pinned at one value (11-16: 1725.9968 kg, 125 times in a row) is a supply-dip clamp;
  both count with the rails and make no lower bound. A recompute uses the parameters
  as they are then. Readings at the ends of the converter's range arrive as
  over-range markers (above) and are reported as gaps. The ignition search uses the
  readings up to the rating.
- **The KG1000 reading screen** (`thrust::screen_kg1000`). Fast real changes are kept,
  spikes are dropped, each with its reason:
  - `rail`: more than 50 kg below zero (the thrust cell is only pressed; an open lead
    reads about −96 kg), or above the rating.
  - `near_rail`: within 2 readings of a rail in the cell's own sequence (at 1 kHz 2 ms,
    at 40 Hz 50 ms). Before, 60 ms, which took the whole 12-13 ignition rise out at
    1 kHz.
  - `spike`: further than `kg1000_spike_ratio` (default 0.5) times the load, at least
    times `kg1000_spike_floor_kg` (default 50 kg), from the median of its 7 readings.
    A change that holds for 4 readings moves that median and is kept however fast it
    is (a centred median follows a monotonic rise exactly); only bursts of 1 to 3
    readings that come back are dropped. Before, 40 kg or 35 %, which dropped the
    stand's real ringing. Spikes in the burn add the flag `kg1000_spikes` (`info`).
  - `marked`: in a span the fire archive marks unreliable for this fire (section 8.2),
    when no reason above drops the reading. A marked reading never makes its neighbours
    suspect.
  - Rails in the burn add `kg1000_clamp`.
  - The evidence (`scripts/burn_outlier_evidence.py`, run on the recorded fires; no
    data in the repository). 12-13, DAQ SD at 1 kHz: the ignition rose 0 to 380 kg in
    9 ms (about 1.4 MN/s, monotonic); after the ignition shock every reading lies within
    0.43 of its median's load (99.9 % within 0.38), ringing included; noise at rest
    0.45 kg; the bad readings were single (671 kg among 290 kg ones, −255 and −232 kg),
    with the readings 1 or 2 places from them disturbed. 11-16, telemetry at 40 Hz: the
    bad readings came alone or in bursts of up to 3 (847 and 924 kg among 180-310 kg,
    2 and 6 kg mid-burn, the 1725.9968 kg clamp), 0.61 to 3.7 off their median, and
    the open lead's garbage lay 1 to 2 readings from clamp readings. The chamber PT
    and the 50 kg cell could not corroborate a change on any recorded fire (the
    chamber PT was disconnected or without signal; the 50 kg cell has its own supply
    spikes), so persistence decides.
  - Against dev before the ratings (40 kg / 35 %, 60 ms, 600 kg) this changed:
    12-13 impulse 14.36 to 14.45 kN·s (+0.6 %) and burn time 7.30 to 7.35 s: the
    ignition rise (0.13-0.15 s, 0 to 380 kg in 9 ms) is measured, not bridged, and the
    stand's ringing is kept. 11-16 impulse 9.06 to 9.24 kN·s (+2.0 %), peak 3.01 to
    3.21 kN, burn time 5.75 to 5.65 s: the same readings are dropped except three the
    35 % rule took out (390 kg at 0.783 s, 278 kg at 1.971 s, 246 kg at 2.551 s), each
    within 0.26 of its median's load, inside the 12-13 ringing (up to 0.43); the peak
    rests on the 0.783 s reading, in the first second that the 2026-11 investigation
    found unreliable; the fire archive marks that second (section 8.2). 10-31 unchanged (4 more taps of 27-37 kg on its zero baseline
    are spikes).
- If the first trusted sample If the first trusted sample
  comes after 0.15 s, the start is bridged with a ramp (0.10-0.30 s) to that level and
  flagged. The KG50 floor is the mode of the readings below both the pre- and
  post-burn levels when it is held within ±1 kg for 0.5 s; the rocket counts as lifted
  only if KG1000 also took load (a flat floor without KG1000 load is flagged
  `kg1000_no_load`, a lower bound). KG50 samples more than 5 kg outside
  [floor, pre-burn] are dropped as supply-dip spikes.
- **A recording that ends in the burn.** No cell has a value after its last reading.
  When the 1000 kg cell still carries more than 20 kg at its last reading (the median
  of its last 0.25 s against its zero before the fire) and that reading comes before
  T+7 s, where its zero after the burn is taken, or, without KG1000 readings, the
  thrust is still above 5 % of its peak at the last KG50 reading, the report says so
  first: flag `burn_not_fully_recorded` (`bad`) and `incomplete`, the sentence for the
  top of the report. The curve stops at the last reading without going to zero, the
  KG1000 zero is its level before the fire, and the KG50 level after the burn is not
  measured: all of the fill reading is taken as burned, so the thrust is never put too
  high. `fill_after_kg`, propellant consumed, Isp, O/F and the tank pressure after the
  burn are left out, the phases lose the burnout and the vapour figures, and the
  prediction comparison holds no total impulse, burn time or peak thrust. Total
  impulse, burn time and peak thrust are lower bounds (`impulse_lower_bound`; the
  notification says "at least"), so the fire stays out of the motor fit. After the
  KG50's last reading the thrust is the KG1000's load alone. Recordings that reach past
  T+12 s are analysed as before.
- **A burn without a report.** When a test fire's main valve opened but there is no
  usable load-cell data around it, or the calculation fails for another reason after a
  burn was found, the burn is not left out silently: `GET /api/burn_reports` lists it
  under `missing` (`id`, `capture_id`, `capture_label`, `simulated`, `reason`, and
  `text`, "No burn report: {reason}. The recording and its raw data are kept.", which
  clients show as it is), and a notification says the same. A valve that opened
  without a burn (no unloading, no thrust) and a flight (no load cells) lack no report.
  The reason is kept in the capture manifest's `details.no_burn_report` and cleared
  when a later calculation (a DAQ or HTFP SD file, a recompute) gives a report.
  Analysis only: the recording and its raw channels are not touched.
- σ = √((0.10·I_KG1000,measured)² + (0.6·I_startup bridge)² + (0.25·I_KG50 term)²).
- On the committed 11-16 window the Rust extraction gives 9.11 kN·s (Python 9.19).
- The DAQ launch-file fetch is scheduled after every Launch, HITL and ground-test
  capture in every mode, polls the safe-state gate every second, and the lead-up fetch
  yields to it while it is scheduled or running.

### 8.2 Readings marked unreliable for one fire

Some fires have load-cell readings that are known to be wrong, though nothing in the
readings alone gives them away (they lie between the clamps and fit their neighbours).
A fire archive record can list them, so the burn report of every recording of that fire
leaves them out (`backend/src/burn_report/marks.rs`):

```json
"unreliable_readings": [
  {"channel": "kg1000", "from_s": 0.0, "to_s": 1.0, "reason": "The first second of this fire is not trusted: ..."}
]
```

- `channel` is `kg1000` or `kg50`; `from_s` and `to_s` are seconds from the burn
  report's ignition reference, both ends included; `reason` is shown in the report. A
  mark with another channel or an empty span is not applied; the flag below counts it.
- **Which reports.** A record's marks apply to a burn whose ignition reference lies
  within 2 s of the record's `ignition_ms` (the 11-16 seed and the report of its
  recording put the ignition 114 ms apart; fires are hours apart). So the capture, an
  imported station recording and a replay of the same fire all get them, no recording
  id is needed, and no fire is named in code. Every other burn is computed exactly as
  before. A recompute (`recompute_folder`) reads the archive at that time; a report
  saved before stays as it is until it is recomputed.
- **What leaving out means.** KG1000: the readings leave the curve like a rail (reason
  `marked` in the screen, section 7), so the peak thrust comes from the other readings.
  The curve bridges the span: at the start with the usual assumed ramp to the first
  trusted level (its impulse counts as `startup_fill_impulse_ns`, weighted 60 % in the
  uncertainty; flag `kg1000_startup_gap` then says "unreadable or marked unreliable"),
  later by joining the trusted readings on each side. The impulse is left out over the
  span too, not only the peak: a reading that is not trusted for the peak is not
  trusted for its area either, and the bridge is the report's existing answer to a
  start it cannot read, with its larger uncertainty. KG50: the readings are taken out
  before the KG50 level and its rolling median are formed; the unloading term joins the
  readings on each side.
- **In the report.** `unreliable_readings` lists the marks applied (each with the
  `fire_id` of its record; absent when none), and the flag `readings_marked_unreliable`
  (`warn`) names the record, each channel and span, the readings left out there and the
  reason, e.g. "KG1000 readings T+0.00 to T+1.00 s (40 left out): The first second of
  this fire is not trusted: ...". Clients show it as any flag.
- **Where marks come from.** The seeds ship them in their `fire.json`
  (`backend/config/fire_archive_seed/`); a station that archived the seed before gets
  them at the next start (a record that has marks keeps its own). On any other record
  an administrator adds the field to the record's `fire.json` on the station.
- **Shipped: the 2026-11-16 fire** (`2026-11-16_static_fire`): KG1000 readings T+0.00 to
  T+1.00 s, because the KG1000 open lead swung between floor and clamp and lifted the
  DAQ's +3V3A reference in that second (docs/loadcell-investigation-2026-11.md
  section 2; Rylan, 2026-12-28). The screen kept a 390 kg reading at T+0.783 s there,
  which set the report's peak (3.21 kN). With the mark (`scripts/burn_outlier_evidence.py`
  on the recording): peak 3.21 to 2.64 kN, impulse 9.24 to 8.69 kN·s (−5.9 %),
  burn time 5.65 to 5.85 s. 40 readings lie in the span; 6 of them (0.783-0.891 s,
  390, 309, 263, 260, 339 and 281 kg) were kept by the screen before and are now
  `marked`; the rest were already rails or next to one. The start is bridged to
  1.05 s (1.73 kN·s of assumed ramp, weighted 60 % in the uncertainty). KG50 is not marked: its supply-dip spikes are already
  removed by the rolling median, and it carries the unloading the KG1000 does not see
  in that second. Every other recorded fire is unchanged.

## 9. Fire archive

`<data>/fire_archive/<YYYY-MM-DD>_<label>/` holds `fire.json` and `thrust.csv` per fire,
outside the rolling store and the event captures and never deleted automatically (an
administrator can delete a record: "Deleting a record" below). Each
record holds the fill (KG50 before/after fill, at ignition), tank pressure and
temperature at ignition, the supercharge target, ambient temperature and weather (from
the plan's snapshot or manual entry), the thrust curve, burn time and impulse, chamber
pressure if valid, the result, the applied plan and its predictions, the data-quality
flags, the review state (`pending` / `accepted` / `rejected`, `exclude_from_fit`,
`reason`, notes, `reviewed_by`, `reviewed_ms`) and, when some of its load-cell readings
are known to be wrong, `unreliable_readings` (section 8.2). An administrator reviews each new
record before it enters the fit.

**Which captures are fires.** A record is simulated only when its data came from a
simulated source: the capture's provenance (simulated firmware or the flight sim). The
station mode does not decide it: a burn recorded with the station in HITL mode on the
real boards and sensors (provenance `hardware`) is a real test fire like one recorded
in test fire mode; records saved simulated by older stations in HITL mode are served
real when their capture's provenance is `hardware`. Every record is labelled "Test
fire" (real) or "Simulated burn", never with a mode name or a date; labels an older
station generated (with "UTC" or "HITL run") are served so, an operator's own label is
kept. A record without a burn (total impulse under 100 N·s, or peak thrust under 50 N)
is no fire: `burn_detected` is false, and a pending one is rejected by the station
(`reviewed_by: "station"`, reason `no burn detected`); it cannot be accepted. If a
recompute later finds a burn, the station's rejection goes back to pending.

**Times.** `ignition_ms` is the ignition in epoch ms on the capture's timeline, which
is network time. Records from older stations get it from their id (whole seconds);
the 2026-11-16 seed ships it.

**Review.** `POST /api/fire_archive/{id}/review` `{status: accepted|rejected|pending,
reason}` is the accept/reject action. It needs settings permission (an administrator),
no Actions unlock, sends no command, and is audited (a message in the station log with
who, the change and the reason). Accepting clears `exclude_from_fit`, rejecting sets
it; a simulated record or one without a burn cannot be accepted. `PATCH` (metadata,
notes) needs the same permission.

**Review migrations.** `backend/config/fire_archive_seed/review_migrations.json` lists
one-time review changes keyed by archive id (`{id, status, reason}`), applied at start
(`fire_archive/upgrade.rs`) only to a record that exists and that no administrator has
reviewed (`reviewed_by` empty, `seed`, `station` or `upgrade`), then remembered in
`<data>/fire_archive/review_migrations.json` so a later review is never overwritten. A
station without the record is not changed; no fire id is written in code. Shipped: the
2026-11-16 seed is rejected (load cells unreliable, so it gets no weight in the motor
fit; the 2026-12-13 test fire replaces it) and the 2026-12-13 test fire
(`2026-12-13_212233_hitl`) is accepted.
An administrator can change either afterwards with the review route. A migrated review
is served with the reason as the station ships it now.

**The list.** `GET /api/fire_archive` leaves out records that are surely no fire: a
measured impulse under 100 N·s or peak under 50 N, no other burn evidence (a valid
chamber peak of 30 psig or more, a burn time or burn phases of 0.5 s or more, 1 kg or
more of fill lost through the burn) and not accepted by an administrator;
`?include_no_burn=1` lists them too. Anything ambiguous stays listed: dead or clamped
load cells read about 0 N·s at a real fire, and a record whose impulse was never
measured (the 10-31 seed) is listed. Accepted
records come first (newest at the top), then pending, then rejected, each group newest
first. Each record carries `status_label` ("Accepted", "Rejected", "Pending review")
and `reason`, the station's plain-language sentence for the status (no board or
program names: "The large load cell did not take the load, so only a lower bound of
the impulse is known."). `review.reason` keeps the stored text.

**Deleting a record.** `POST /api/data/delete` with `{kind: "fire_archive", id}`
(administrators, `delete_saved_data`; preview first with `/api/data/delete/preview`;
[backend contract](backend-contract.md#deleting-saved-data)) removes the record's
folder. Every record that is not simulated needs `protected: true`; the
record the motor fit uses also needs `accepted_fire: true`, and the preview's
`consequence` says what the fit falls back to. The deletion is remembered in
`<data>/fire_archive/deleted.json`: a seed is not written back at the next start and
a recompute of the capture's burn report does not add the record again (no undo route:
remove the ids from that file and restart). The capture and its burn report stay.

Record ids are `<YYYY-MM-DD>_<HHMMSS>_<kind>` (UTC of the ignition reference) for burn
reports and `<date>_<label>` for imports; a recomputed report updates the same record
(numbers and flags) and keeps its review. The seeds are compiled in from
`backend/config/fire_archive_seed/` and written only when missing, so a review of a
seed survives restarts; a quality flag a seed gained since it was archived is added at
start (the review stays), except to a seed an administrator accepted: that review
overrules a flag such as "no weight in the fit". The 2026-10-31 seed is `rejected` and excluded (lower bound
only). The 2026-11-16 seed is `rejected` and excluded too, with the flag
`load_cells_unreliable`: its load cells were unreliable, so it gets no weight in the
motor fit (Rylan, 2026-12-09). Its record, thrust curve and tank trace stay for
reference, and an administrator can still accept it or a newer fire. The motor fit reads `fire_archive::fit_inputs(state)`: accepted, not excluded,
not simulated records with a burn and a fill (σ defaults to 10 % when missing).
The supercharge recorded for a burn is the station's nitrous pressure target when the
report was saved; ambient temperature and weather come from the launch capture's
`details.apogee_plan` (`plan.weather`) when present.

Derived data (section 8.1): each record stores `phases` (with its `detector_version`),
`tank_psi_max` and `chamber_peak_psi`, and the traces they come from: `thrust.csv`,
`tank.csv` and, when the chamber PT read, `chamber.csv` (0.1 s medians, psig). A record
from a burn report takes the report's values. At start the station recomputes the phases
of every record whose stored detector version is older than the current one (or that has
none) from its stored traces, and fills a missing tank maximum or chamber peak; reviews
are never touched. The 10-31 seed ships its tank and chamber traces for this. Served
only: `environment`, the conditions at the fire from the record (`tank_temp_c` as
`measured`, else the saturation temperature of `tank_psi_at_ignition`; `ambient_c`;
the weather's surface pressure). The motor learning reads the phases of accepted fires
(docs/model-learning.md, "Burn phases").

### 9.1 Merged samples, provenance and gaps

Every burn report and fire record carries `channels[]`, one entry per channel that has
data (`kg1000`, `kg50`, `tank`, `chamber`; `burn_report/channels.rs`):

| field | meaning |
|---|---|
| `channel`, `label`, `unit` | key, plain name ("1000 kg load cell", "50 kg load cell", "Tank PT", "Chamber PT"), `kg` or `psig` |
| `primary_source` | the source with the most rows in the window |
| `sources[]` | `{source, kind, rows, rate_hz}`: `source` is `daq_sd`, `htfp_sd`, `daq_telemetry`, `valve_board_telemetry` or `htfp_live`; `kind` is `sd` or `radio`; `rate_hz` = 1000 / that source's median spacing |
| `rows`, `effective_rate_hz`, `sample_rate_hz` | rows in the window, rows per second over the window, 1000 / the merged median spacing |
| `window_from_s`, `window_to_s` | the report window (ignition reference −10 s … +30 s) |
| `gap_threshold_ms` | a hole is a gap above max(100 ms, 5 × the merged median spacing) |
| `gaps[]` | `{from_ms, to_ms, from_s, to_s, duration_s, overlaps_burn}`: no sample from any source between the last sample before and the first after (or the window edge); `*_ms` network-time epoch ms, `*_s` from the ignition reference |
| `longest_gap_s`, `gap_total_s`, `gap_overlaps_burn` | summary; the burn is ignition reference … burn end (at least 0.5 s) |
| `filled[]`, `filled_spans` | runs of a non-primary source (`{from_s, to_s, source, rows}`, at most 200 listed; `filled_spans` counts all): where the primary source had a hole the other filled |
| `degraded[]` | `{from_s, to_s, received_pct, longest_gap_s, overlaps_burn}`: stretches of at least 1 s (500 ms bins) where the channel got under half the samples of its slowest source's normal rate, so samples arrive only in bursts; a stretch one gap already covers is not repeated here |
| `summary[]` | plain lines: one per degraded stretch ("Tank PT mostly not received T-9.50 s … T+2.00 s (11.50 s): 17 % of samples, longest gap 0.96 s, during the burn") and one per gap of 0.5 s or more that overlaps none of them ("Tank PT not received T+21.05 s … T+24.56 s (3.51 s)"); shorter gaps are only in `gaps[]` |

A gap or degraded stretch that overlaps the burn adds the quality flag
`data_gap_in_burn` (`warn`) with those summary lines (or the longest such gap when
all are under 0.5 s): the values there are not measured, and plots must not draw a line across
any gap. The fire record adds `gap_overlaps_burn` at its top level.

**Full-rate data.** The merged samples are written beside the report
(`burn_samples.csv` in the capture folder) and into the fire record (`samples.csv`):
`t_ms,t_s,channel,value,source`, one row per sample at the source's own rate (the DAQ
SD at 1 kHz for the load cells and the chamber PT), `inf` / `-inf` for over-range
markers, the window above. `GET /api/fire_archive/{id}/samples` serves it (CSV,
ViewData); `?every_ms=N` thins it for plotting to the first sample per channel in each
N ms bucket, keeping the samples on both sides of every hole longer than N. The 0.1 s
curves (`thrust.csv`, `tank.csv`, `chamber.csv`) stay the plotting traces;
`GET /api/fire_archive/{id}/thrust` adds `channels` so the gaps can be drawn on them.
A record is about 30 bytes per sample (about 4 MB for a 40 s window with three 1 kHz
channels).

**Clock alignment.** Everything is on network time, the clock behind
`GET /api/network_time`: the station's rows by their `source_timestamp_ms` (the
board's network timestamp, set by the SEDSnet time sync), the board SD rows by
`timestamp_ms` when their `time_source` is `network`. Rows on a board's local clock
(`local`, before the board had network time) are never merged: they have no known
offset, and the station does not guess one. No offset is fitted between SD and radio
rows; the same sample carries the same network timestamp in both (the DAQ stamps its
SD rows and its packets from one clock), so a row present in both is deduplicated by
the coverage rule above.

**Valve Board tank PT.** The Valve Board has no SD card. Its PT reaches the station
over the radio (`OX_TANK_PRESSURE` / `PRESSURE_TRANSDUCER_CALIBRATED`) and the DAQ's SD
file as `valve_pressure_psi` (the VB's 250 Hz `VALVE_PRESSURE_SD_V1` stream). The
merge takes whichever has a sample; a stretch neither has is a gap.
`TANK_PRESSURE_SELECTED_PSI` (sender `GS`) is no third source: it is the station's
20 ms decimation of the chosen tank PT (`htfp_live/tank_source.rs`), the Valve Board
PT whenever it is healthy, so it has the same holes.

## 10. API

| Route | Who | |
|---|---|---|
| `GET /api/apogee_planner` | view | settings, last plan, applied plan, weather cache, motor fit (`fires[].fire_ms`), apply gate, post-flight comparison; `apply_preview`, `available_fires`, `excluded_fires`, `station_limits` (regulators, Launch mass window, fill tolerance), `station_pressure`, `weather_fetch`, `recovery`, `openrocket_check` |
| `PUT /api/apogee_planner/settings` | admin | planner settings, merged into the stored ones (fields left out are kept); a body naming another settings `version` is refused with 409 |
| `POST /api/apogee_planner/weather/fetch` | send commands | fetch the forecast (refused unless enabled; 429 while one runs; within 60 s of the last request returns the cache) |
| `POST /api/apogee_planner/compute` | send commands | compute a plan from the current settings and weather |
| `POST /api/apogee_planner/apply` | send commands | `{plan_id}`; writes fill targets (gated, logged) |
| `POST /api/apogee_planner/ork` / `DELETE` | admin | import a `.ork` (raw body) / back to the default vehicle |
| `POST /api/apogee_planner/calibrate_flight` | send commands | `{actual_apogee_m?}` add a drag calibration point from the last flight |
| `/api/model_learning/...` | see docs/model-learning.md | learned model versions (candidate, review, accept, roll back) and the flight records they learn from; a plan's `learned_model` names the version it flew |
| `GET /api/apogee_planner/sim_environment` | view | weather snapshot for the sim |
| `POST /api/apogee_planner/sim_environment/apply` | admin | write the plan's weather into the firmware sim's `conditions` |
| `GET /api/burn_reports`, `GET /api/burn_reports/{id}` | view | burn reports (provisional/final): the list is `{reports, missing}` (`missing`: the burns without a report, section 8); a report carries `incomplete` when the recording ends in the burn (section 8), and `tank_psi_max`, `environment`, `phases` (section 8.1), `tank_pressure_source` and `tank_secondary_curve` (section 8, 3a), `chamber_pressure_source` and `chamber_secondary_curve` (3b) |
| `POST /api/board_sd/uploads?filename=` (and `GET`, `/{upload_id}`, `/{upload_id}/attach`) | upload board data | any board's SD file, matched to its fire with no recording id; docs/integration/external-board-sd-format.md |
| `GET /api/fire_archive` | view | archived fires, each with `ignition_ms`, `review` (`status`, `reason`, `reviewed_by`, `reviewed_ms`, `exclude_from_fit`, `notes`), `in_fit`, `burn_detected`, `simulated`, `phases`, `tank_psi_max`, `chamber_peak_psi` and the served `environment` |
| `POST /api/fire_archive/{id}/review` | admin | `{status, reason}`: accept or reject a fire (audited, no command) |
| `PATCH /api/fire_archive/{id}` | admin | review fields, notes, metadata |
| `POST /api/fire_archive/import` | admin | import a past fire record |
| `GET /api/flight_review/live` | view | the dashboard's Motor & flight tab: the open launch capture's motor values and flight summary from the live cache, and the newest saved launch capture |
| `GET /api/flight_review/recording/{id}` | view | the same for any replay source (capture, rolling segment or range, `merge-sd.*`, `sd-only.*`, `fire.*`), `?from_ms&to_ms` optional; without a range also `prediction_accuracy` (below) |
| `GET /api/flight_review/recording/{id}/motor_export`, `.../flight_export` | view | ZIP bundles (CSVs, SVG/PNG charts, JSON + text values, HTML/PDF report, provenance); without a range, the burn window / Launch to touchdown; `raster=false` leaves the PNG charts and PDF report out. Contents: `backend/src/flight_review/export.rs` |

**Prediction accuracy** (`backend/src/flight_review/accuracy.rs`). A whole-recording
review (no `from_ms`/`to_ms`) carries `prediction_accuracy`: how the live predictor's
recorded stages (docs/live-prediction.md, "History") compared with what happened. A
custom window leaves the field out (so a replay bundle's offline answer of a window
equals the station's); the whole review in a bundle (`derived/flight_review.json`)
has it.

- *Matching.* The history records whose `flight_id` is one of the files the
  recording covers (`flight_ids`: a rolling segment or session file itself, an
  event capture's `source_segments` (also for its `merge-sd.*`, `sd-only.*` and
  `fire.*` forms), a range's segments), then by time to this flight (the launch is
  the earliest of Launch acceptance, T-0 and liftoff): ground stages before the
  launch and after the previous flight's last in-flight or post-landing record
  (at most 24 h before), in-flight records from 5 min before the launch to 5 min
  after touchdown, post-landing records until the next ground stage (at most 6 h).
  A ground-stage record written while an earlier segment that the recording does
  not cover was recording is not matched.
- *Actuals.* The flight summary's apogee (`apogee`), maximum speed (`max_velocity`)
  and landing point (`landing`); one it lacks is `null` with the note "not
  recorded", never estimated. Burnout is not in the prediction records, so it is
  not compared.
- *Errors.* `error` = actual − predicted and `error_pct` of the prediction (the
  burn report's `comparison_row`); the landing miss is the distance and bearing
  from the predicted point to the actual landing.
- *Test fire.* In a `test_fire` recording (or one without a flight) the block is
  `kind: motor`: the burn report's own `comparison` (impulse, burn, liquid and
  vapour burn, transition, peak thrust; section 8 and docs/live-prediction.md,
  "Motor prediction"), not recomputed.

Fields: `kind` (`flight`, `motor`), `title`, `status` (`compared`, `no_history`: no
history on this station, `no_match`: none of it this flight's, `no_prediction`:
motor without a prediction), `status_label`, `flight_ids`, `records_matched`,
`time_zero_ms` and `time_zero_label` (liftoff, else T-0, else Launch acceptance: the
reference of every `t_s`), `actual` (`apogee_m`, `apogee_source`, `max_speed_mps`,
`max_speed_source`, `landing_lat_deg`, `landing_lon_deg`, `landing_source`),
`columns` (`id`, `label`, `unit` of the compared quantities), `stages` (the
pre-fill target and post-fill estimate standing at launch, the first and last
in-flight refinement, the last post-landing area) and `refinements` (every
in-flight record by `seq`), each row `record_id`, `stage`, `label`, `seq`,
`created_ms`, `t_s`, `detail` (the fill it was for, the landing source), `metrics`
(`id`, `label`, `unit`, `predicted`, `actual`, `error`, `error_pct`, `note`: "not
recorded" or "not predicted by this stage") and `landing` (`predicted_lat_deg`,
`predicted_lon_deg`, `distance_m`, `bearing_deg`, `note`); `apogee_chart` (`title`,
`unit`, `x_label`, `points` {`t_s`, `value`, `stage`, `label`, `before_launch`},
`actual` (the reference line, `null`: not recorded), `actual_label`);
`landing_convergence` (left out when the records hold none; how the landing estimate converged, docs/live-prediction.md "Landing trace": from the newest post-landing record's `output.landing_trace`, `actual`, `points` {`t_s` from the time zero, `source`, `label`, `lat_deg`, `lon_deg`, `error_m`}, `last_by_source` {source: {`label`, `t_s`, `error_m`}}, `note`); `apogee_convergence` (how the live apogee converged, docs/live-prediction.md "Live
apogee": `title`, `unit`, `x_label`, `confidence` (0.9), `points` (every in-flight
update from the records' `apogee_trace` after liftoff, evenly thinned to at most 600,
the last kept: `seq`, `t_s` (from the data time each update was made from,
`from_t_ms`), `apogee_m`, `low_m`, `high_m`, `basis`, `error_m` and `error_pct`
(actual − predicted), `band_held`), `actual`, `actual_label`, `marks` (the first
update, the last in the burn, the first in the coast, the first on the measured
apogee, the last: `id`, `label`, `t_s`, `apogee_m`, `low_m`, `high_m`, `error_m`,
`error_pct`), `within_5pct_from_s` and `within_1pct_from_s` (from when every later
update stayed within 5 % / 1 % of the actual), `band_held_share` (the share of
updates whose band held the actual), `updates`; no actual: no errors, and the label
says "not recorded"); `landing_plot` (`title`, `reference` (`actual landing`, else `pad`), `actual`,
`pad` and `predicted` points {`label`, `stage`, `lat_deg`, `lon_deg`, `east_m`,
`north_m`} around the reference); `motor` (`prediction_label`, `measured_label`,
`rows`: the comparison rows); `notes`. The flight export (no range, matched
history) adds `prediction_accuracy.json`, `prediction_accuracy.csv` (one row per
record) and the same tables in `report.html` and `flight_summary.txt`. Contract
fixtures: `flight-review/prediction-accuracy` (a flight capture's whole review),
`flight-review/prediction-accuracy-test-fire`.

**What the review marks SIMULATED** (`backend/src/flight_review/labels.rs`). Both
`LiveReview` and `RecordingReview` carry `simulated` (any section), `motor_simulated`,
`flight_simulated`, `simulated_notice` (the station's text for the notice, `null` when
everything is real) and `mode_label` (the mode's display name); the frontend renders
them as given and never decides from the mode id. Only an actual simulated data source
marks data simulated: the sim switches (simulated firmware, the internal flight sim,
the FlightSim runtime) now for the live review, the capture's provenance, or a fire
archive record that is itself simulated. The integrated ground test's replay flag
(`igt_active`: IGT mode, or HITL with the HITL replay) marks only the flight (the FC
flies recorded flight data) and leaves the stand's motor real. HITL by itself is not
simulation: a HITL fire or launch on hardware is reviewed, saved and exported as real
data. Each export bundle's provenance and `SIMULATED DATA` banner follow its own
section's flag.

## Notes for the sim

The firmware sim's load-cell model should produce the stand behaviour of section 7 so
the burn report sees what the real stand produces: KG50 reads hanging mass (rocket +
propellant) minus thrust/g until thrust exceeds the weight, then its zero-load value
(plus the supply-dip spikes if those faults are modelled); KG1000 reads 0 until lift-off
and thrust/g − m(t) after, with a short gap-closing delay (tens of ms) and contact
spike; the rocket drops back onto KG50 when thrust falls below the weight. Its
`conditions.ambient_c` should drive the N2O vapour pressure in the tank model (ESDU 91022,
`shared/flight_predictor/src/n2o.rs`), and winds aloft could be added to `conditions` so a
rehearsal flies the plan's whole wind profile.

## 11. Validation (2026-11-30)

**Against OpenRocket** (`planning_tests::the_ork_stored_simulations_agree_with_the_station_model`,
the station's Rust model on SWEET_V6.ork's six stored simulations; OpenRocket first):

| Simulation | OpenRocket | Station | Error |
|---|---|---|---|
| TESTFIRE_NOTFULLOXTANK | 2729.1 m | 2679.9 m | −1.80 % |
| IREC_STANDARDREPORT | 2111.5 m | 2081.9 m | −1.40 % |
| Simulation 1 (2.2 m/s wind) | 2798.8 m | 2748.7 m | −1.79 % |
| Simulation 2 | 2780.4 m | 2722.4 m | −2.09 % |
| Simulation 3 | 2902.3 m | 2837.7 m | −2.23 % |
| Simulation 4 | 2076.4 m | 2055.3 m | −1.02 % |

Peak speed within 2 %. The station is 1-2 % lower: its +10 % friction and 0.02 Cd
protuberance allowance, which this OpenRocket model does not have.

**Against a flight.** The station has no recorded flight of this vehicle yet (the
recordings on this workstation are pad, fill, test-fire and IGT captures). The nominal_10k
mock flight (`tools/flight_profile`, full Python descent) is matched within −0.07 % in
apogee and 30 m in landing (docs/flight-plans.md). After the first flight, the planner's
post-flight comparison (predicted vs FC apogee) and **Add calibration point** take over;
the calibration now flies the plan's own motor (the physics motor when the plan used it),
so a flight that reaches the prediction gives a drag scale of 1.

**Motor fit.** The fit uses the 2026-11-16 static fire (9.19 kN·s, the only accepted fire
with a curve); the synthetic two-fire case in `planning_tests` checks that the
selection moves the fit.

**End to end.** docs/flight-validation.md: the planner, the plan and an "actual" flight
on the day's true weather with an unmodelled motor, drag and recovery (the station's model
with gusts, or `tools/flight_profile/flightsim.py`), compared over generated scenarios,
plus the replay of the recorded mock flights and test fires
(`python3 scripts/validate_flight_plan.py`).
