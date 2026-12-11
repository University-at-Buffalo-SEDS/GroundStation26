# Model learning

The planner's models (docs/apogee-planner.md) are fixed by design data and the one fire
the station has fitted so far. The model learning (`backend/src/model_learning.rs`)
refines them as the station measures more: test fires refit how the motor depends on the
burn's conditions and the burn's liquid and vapour durations, and flown flights refine
the drag against Mach, the descent rates, the deployment timing and the landing
dispersion. Every refit is a **versioned candidate**
that an operator reviews and accepts, like a fire in the fire archive; until one is
accepted, plans fly the base models exactly as before.

Nothing here commands anything. A learned version changes predictions (plans, flight
plans, the loss-of-signal estimate); a plan made with it says so, and "Set as fill
targets" stays the only write, with its own confirmation.

```
fire archive (accepted fires) ─┐                       ┌─► plans: motor impulse × k(conditions)
                               ├─► candidate version ──┤   flight plans: drag table, recovery,
flight records (accepted) ─────┘   (quality, rejected,  │   dispersion scale
  ▲ the station records every      changes)  operator  └─► LOS estimate: drag, recovery, dispersion
  │ flight, pending review                    accepts
  └─ import (another station, the FC SD card)
```

## 1. Using it

1. **Data.** Test fires come from the fire archive (accepted, not excluded, not
   simulated; docs/apogee-planner.md section 9). Flights: the station records every flight
   it sees (section 4) as a pending flight record; an administrator can also import one.
   Review each flight: `PATCH /api/model_learning/flights/{id}` with `{"status":
   "accepted"}` (or `rejected`, `exclude_from_fit`, `notes`). Simulated flights (a
   simulated source: firmware sim or flight sim; the integrated ground test's replayed
   flight; a mock flight) are recorded with `simulated: true`; they enter only if an
   operator accepts them. A flight flown in HITL (or any mode) on hardware is real.
   Flight records saved before 2026-12-05 in a mode other than normal were marked
   simulated by the mode; the record keeps no provenance to tell them apart, so they
   keep the stored flag (the review still decides whether they enter).
2. **Candidate.** `POST /api/model_learning/candidate` learns a new version from all
   accepted data. It lists, for review: the fires and flights it used (provenance), the
   data it rejected and why, the guards that held something, the fit quality per
   component, and the reference predictions with the active version and with the
   candidate (`changes`: a 6.0 kg fill on the planner's weather, 15 °C colder and warmer:
   apogee, impulse, landing drift). A newer candidate replaces an unreviewed older one.
3. **Accept** (`POST /api/model_learning/versions/{v}/accept`, `{notes,
   confirm_large_change}`): the version becomes active and the previous one `superseded`.
   A version that moves any reference apogee or impulse by more than 10 % needs
   `confirm_large_change: true`. **Reject** a candidate with `.../reject`.
   **Roll back**: accept an earlier (superseded) version. **Base models again**:
   `POST /api/model_learning/deactivate`. Every action leaves a station message.
4. Plans computed afterwards carry `learned_model: {version, components}` and a new
   inputs hash (an older plan becomes stale for "Set as fill targets").

## 2. What is learned

### Motor: impulse against the burn's conditions

`model_learning/motor_fit.rs`. For each accepted fire the base motor model (the planner's:
the physics motor, else the impulse-scaling fit) predicts the impulse for that fire's fill,
N2O temperature and tank pressure. The residual is regressed on the standardised
conditions:

    ln(I_measured / I_model) = b0 + Σ b_j x_j,   x_j = (condition_j − centre_j) / scale_j

| Condition | Centre | Scale | Source on the fire record |
|---|---|---|---|
| N2O temperature | 15 °C | 10 °C | `tank_temp_c`, else the saturation temperature of the tank pressure (self-pressurised), else ambient |
| tank pressure | 600 psi | 150 psi | `supercharge_psi`, else `tank_psi_at_ignition` |
| ambient temperature | 15 °C | 10 °C | `ambient_c` |
| ambient pressure | 90 kPa | 5 kPa | the record's weather `surface_pressure_pa` |
| fill mass | 6 kg | 2 kg | `fill_kg` |

A plan applies `k = exp(b0 + Σ b_j x_j)` to the motor's impulse (thrust scaled) for the
plan's fill, tank temperature, tank pressure (the supercharge, at least the vapour
pressure) and the weather's ambient temperature and pressure: in the solver, the band,
flight plans and the reference predictions. So a fill planned on a cold morning or with a
warm tank uses what the archive says about such burns.

Fit: weighted least squares (weight 1/(σ_I² + 2 %²)), ridge priors (σ 0.10 on b0, 0.05 on
each condition), Huber reweighting (k = 2). Guards:

- a fire more than ln 1.6 from the model (+60 % / −37 %) is rejected as a data problem
  (load-cell calibration, a partial burn), not a condition effect;
- with four or more fires the worst residual beyond 3.5 σ is rejected and the fit repeated;
- a condition fewer than 3 fires record, or that the fires span by less than half its
  scale (5 °C, 75 psi, 2.5 kPa, 1 kg), is **held at no effect** and the guard says so;
- coefficients are clamped (|b0| ≤ 0.25, |b_j| ≤ 0.15) and the factor to ±25 %
  (e^±0.25).

With one accepted fire (today: 2026-11-16) every condition is held and only the bias can
move, shrunk by its prior; the physics fit already fits that fire, so the learned bias is
near zero. The correction starts to mean something once fires span temperatures and
pressures.

### Burn phases: liquid and vapour burn times against the burn's conditions

`model_learning/phase_fit.rs`. Every accepted fire with a detected liquid→vapour
transition (`phases` on the fire record, docs/apogee-planner.md section 8.1) gives a
measured liquid burn time (ignition to the transition) and vapour burn time (transition
to burnout). The physics motor (the planner's hybrid model; without it the fire is listed
as rejected) predicts both for the fire's fill, N2O temperature and tank pressure:
ignition at 5 % of the model's peak thrust, the model's liquid running out
(`liquid_end_s`), burnout at 5 %. Each ratio is regressed on the same standardised
conditions as the impulse, with the same machinery (weighted ridge, Huber, the gate, the
outlier rejection, held conditions):

    ln(t_measured / t_model) = b0 + Σ b_j x_j     (liquid and vapour separately)

Durations get wider priors and bounds than the impulse (the model's vapour tail is the
least certain part of the burn): prior σ 0.25 on b0 and 0.10 on each condition, a model
floor of 5 %, each fire's σ from its transition σ and 0.05 s of timing, a gate at ln 2
(a missed knee or a partial burn, ×2 or ÷2 from the model), coefficients within ±0.5
(b0) and ±0.25, the factor within e^±0.5.

Applied: `solver::Input::predicted_phases` multiplies the physics motor's liquid and vapour
burn times by the factors for the plan's fill, tank temperature, tank pressure and
weather. A flight or burn plan's `burn.phases` gives `model_liquid_burn_s`,
`model_vapor_burn_s`, `liquid_burn_s`, `vapor_burn_s`, `burn_s` and `learned` (whether an
accepted version corrected them), and a candidate's reference predictions carry
`liquid_burn_s` and `vapor_burn_s` before and after. The thrust curve itself is not
reshaped: the impulse correction above stays the only change to what the flight flies.

With the 2026-11-16 fire alone (detected liquid 2.72 s from the archived curves against
the model's 3.14 s; vapour 2.93 s against 1.87 s) every condition is held and only the
biases move, shrunk by their priors toward the model.

### Flights: drag, recovery, dispersion

`model_learning/flight_fit.rs`. A flight record holds the barometer altitude (AGL), GPS
positions (east/north of the pad and GPS altitude), the events (burnout, apogee, drogue,
main, main altitude, landing), the weather it flew and what the plan predicted (apogee,
landing point and 95 % ellipse). From each accepted flight:

| Quantity | How | Prior (the vehicle's) | Plausible |
|---|---|---|---|
| drogue rate (at the drogue reference altitude) | altitude slope over 4 s windows from drogue + 4 s to main − 2 s, each scaled by √(ρ(h)/ρ_ref); median, σ = MAD/√n (≥ 2 %) | `drogue_descent_mps` ± 10 % | 0.5-2× |
| main rate (at the ground) | the same from main + 4 s to 15 m AGL, scaled to ground density | `main_descent_mps` ± 10 % | 0.5-2× |
| drogue delay after apogee | drogue − apogee (σ 0.15 s) | `drogue_delay_after_apogee_s` ± 0.5 s | 0-10 s |
| main deployment altitude | the altitude at the main event (σ 8 m) | `main_deploy_alt_agl_m` ± 30 m | 0.4-2× |
| drag against Mach | coast from burnout + 2.5 s to apogee − 3 s, 4 s windows every 2 s: a quadratic fit of the altitude gives the vertical acceleration, `a_z = −k·v_z/v − g` gives the drag deceleration k (the drag acts along the airflow; GPS gives the horizontal speed, the weather the wind); per Mach bin the least-squares scale of the model's drag (no learned table, scale 1) to the observed | 1.0 ± 0.10 per bin | 0.5-2.0 |
| landing dispersion | the actual landing's squared Mahalanobis distance m² in the predicted 95 % ellipse | scale 1, worth 3 flights | m² > 50 (7 σ) is a recovery failure, rejected |

Mach bins: 0.25-0.40, 0.40-0.55, 0.55-0.70, 0.70-0.85, 0.85-1.00, 1.00-1.30 (below Mach
0.25 the drag is under 0.5 m/s² and barometer noise dominates). Each quantity is combined
over the flights as the prior-weighted mean (inverse variance) after the guards: a value
outside the plausible range is rejected; with three or more flights one more than 3.5
robust σ from the median of the others (leave one out) is rejected as an outlier; the
result is clamped to the plausible range. The dispersion scale is
`√((3 + Σ m²/2) / (3 + n))` (E[m²] = 2 for a calibrated 2-D ellipse), clamped 0.5-3, and
the mean landing miss is reported as the bias (information only).

Applied: the drag table becomes the vehicle's `aero.cd_mach` (multiplier against Mach,
linear between points, flat outside) and **replaces** the single flight-calibration drag
scale (`calibrate_flight`'s `cd_scale`, learned from the same flights); the recovery values
replace the vehicle's; the dispersion scale multiplies the wind's speed and direction σ in
the flight plan's Monte Carlo and in the loss-of-signal estimate.

## 3. Evidence: synthetic datasets with a known truth

`backend/src/model_learning/tests.rs` (run with `-- --nocapture` to print the tables).

**Motor.** Fires with conditions drawn over −5..35 °C N2O, 400-900 psi, 85-100 kPa,
4-9 kg, 3 % measurement noise, and a true dependence of +3 % bias, +5 % per 10 °C of N2O,
−3 % per 150 psi, +2 % per 5 kPa. Held-out error of the learned factor (mean of five
archives):

| Accepted fires | 0 (base model) | 3 | 6 | 12 | 24 | 48 |
|---|---|---|---|---|---|---|
| factor error (RMS) | 7.03 % | 5.91 % | 3.55 % | 2.72 % | 1.75 % | 0.88 % |

With 48 fires every coefficient is within 0.015 of the truth. A fire 45 % low and one
25 % high added to 16 good fires are both rejected and the coefficients move by less than
0.01. Five fires at one temperature hold the temperature coefficient at no effect.

**Burn phases.** Fires with conditions drawn as above, model liquid burn times of
0.55 s/kg of fill (+0-0.4 s), model vapour tails of 1.6-2.2 s, a true liquid burn 15 %
shorter than modelled, 6 % shorter per 10 °C of N2O and 4 % longer per 2 kg of fill, a true
vapour tail 40 % longer and 8 % longer per 10 °C, the transition detected with 0.1 s
scatter. Held-out error of the learned factors (mean of five archives):

| Accepted fires | 0 (model) | 1 | 3 | 6 | 12 | 24 | 48 |
|---|---|---|---|---|---|---|---|
| liquid factor error (RMS) | 18.74 % | 10.83 % | 5.62 % | 4.81 % | 2.76 % | 1.27 % | 0.62 % |
| vapour factor error (RMS) | 29.33 % | 14.05 % | 6.06 % | 5.34 % | 3.36 % | 1.70 % | 0.82 % |

With 48 fires every coefficient is within 0.03 of the truth. A missed knee (a liquid burn
at 30 % of the model's) among 12 good fires is rejected at the gate and the coefficients
move by less than 0.01; one fire holds every condition.

**Flights.** Flights flown by the station's model with a true drag 10 % high at Mach 0.2,
5 % at 0.5 and −8 % at 0.8, a drogue 12 % faster and a main 10 % slower than the
vehicle's, the drogue 1.6 s after apogee and the main at 400 m, recorded as an FC would
(barometer 50 Hz with 0.3 m noise, GPS 10 Hz with 2 m noise):

| Flights | drogue m/s | main m/s | delay s | main m | drag at Mach 0.33 (truth 1.079) |
|---|---|---|---|---|---|
| prior | 25.00 | 6.80 | 1.20 | 457.2 | 1.000 |
| 1 | 27.87 | 6.16 | 1.57 | 401.7 | 1.075 |
| 2 | 27.95 | 6.13 | 1.58 | 398.5 | 1.088 |
| 4 | 27.98 | 6.13 | 1.59 | 398.5 | 1.068 |
| 8 | 27.99 | 6.12 | 1.60 | 397.4 | 1.077 (and 1.050 at Mach 0.48, truth 1.054) |
| truth | 28.00 | 6.12 | 1.60 | 400 | |

A 12 kN·s flight flown with the learned model reaches 2305 m against the truth's 2308 m
(the base model: 2329 m). A failed drogue (3× the rate) and a torn one (1.5×) among five
good flights are both rejected and the estimate of the good flights stands. Landings
scattered 1.6× wider than their ellipses give a dispersion scale of 1.84 after 3 flights,
1.95 after 10 and 1.60 after 40; a landing 7 σ out is rejected.

**Recorded flights.** The five committed IGT mock flights (`test-data/igt`, the FC SD
barometer and GPS files from `tools/flight_profile`) give a drogue rate of 24.9 m/s (the
vehicle's 25.0), a main rate of 6.39 m/s (6.8; the mocks' own summaries say 6.2-6.7 at the
ground) and a main altitude of 450 m, with `off_nominal`'s late main (293 m) rejected as an
outlier. Their drag comes out 0.93-0.95: the mocks' barometer model includes the static
port's pressure error (it reads high in the coast), which a drag fit reads as less drag. A
real FC's port error does the same; review the drag table against the flight's own
apogee before accepting it, and prefer flights whose barometer was checked.

## 4. Flights the station records

`model_learning/recorder.rs`. From the first in-flight state (the FC's detailed phase, else
the station's) to Landed (or two minutes out of flight) the station keeps every rocket GPS
fix and FC barometer altitude (`BAROMETER_DATA`) and the flight-state changes. At the end
it saves `<data>/model_learning/flights/flight-<start ms>.json` as **pending**: events from
the state changes (Coast = burnout, Descent = drogue, Reefing = main, Landed) and the data
(apogee = the highest 1 s barometer mean; the main altitude from the barometer; the
landing = the median of the fixes after touchdown), the weather the station flew, and the
applied plan's predictions (apogee, landing point = the Monte Carlo ellipse centre, the
95 % ellipse). It is read-only: it only listens.

## 5. API

| Route | Who | |
|---|---|---|
| `GET /api/model_learning` | view | `active` (full), `candidate` (full), `versions` (summaries: version, status, who/when, components, counts, `large_change`), `flights` (summaries without samples), `data` (accepted fires, accepted and pending flights), `large_change_pct` |
| `GET /api/model_learning/versions/{v}` | view | one version in full |
| `POST /api/model_learning/candidate` | send commands | learn a candidate from the accepted data (409 when there is nothing) |
| `POST /api/model_learning/versions/{v}/accept` | send commands | `{notes?, confirm_large_change?}`; 409 for a large change without the confirmation, an active or replaced version |
| `POST /api/model_learning/versions/{v}/reject` | send commands | `{notes?}`; candidates only |
| `POST /api/model_learning/deactivate` | send commands | no version active: the base models |
| `GET /api/model_learning/flights/{id}` | view | one flight record with its samples |
| `PATCH /api/model_learning/flights/{id}` | send commands | `{status?: pending/accepted/rejected, exclude_from_fit?, notes?}` |
| `POST /api/model_learning/flights` | admin | import a flight record (JSON as stored; starts pending; id 1-96 of `[A-Za-z0-9_-]`; at most 200 000 samples) |

A version (`ModelVersion`): `version`, `status` (`candidate`, `active`, `superseded`,
`rejected`), `created_ms`, `created_by`, `reviewed_by`, `reviewed_ms`, `notes`, `params`
(`motor`: `coef` [b0, one per condition], `sigma`, `fitted`, `fires`; `phases`: `liquid`
and `vapor`, each like `motor` or null; `cd_mach`: [[Mach, multiplier]]; `recovery`: the
four values or null; `dispersion_scale`), `provenance`
(`fires`, `flights`, `rejected` [{id, component, reason}], `motor_model`,
`vehicle_source`), `quality` (`motor`: fires, RMS before/after %, reduced χ², per
condition effect % per scale and its σ, per fire before/after %, held; `phases`: `liquid`
and `vapor`, each with fires, RMS before/after %, intercept %, per condition effect and σ,
per fire measured and model s with before/after %, held; `recovery`: per
value prior, σ, estimate, σ, flights, rejected, clamped; `drag`: per bin; `dispersion`:
scale, flights, landing bias; `flights`: what each flight measured), `guards`, `changes`
(`against`, `cases` [{case, before, after, apogee_change_pct, impulse_change_pct,
drift_change_m}]; `before`/`after` also give `liquid_burn_s` and `vapor_burn_s`),
`large_change`. Rejected phase data names the component `phases` (no transition, no
physics motor), `phases.liquid` or `phases.vapor` (the gate, an outlier).

Storage: `<data>/model_learning/models.json` (the newest 50 versions; the active one is
always kept) and `<data>/model_learning/flights/<id>.json`, both written atomically.
