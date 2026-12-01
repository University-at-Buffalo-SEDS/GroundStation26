# Flight-plan validation

`backend/src/flight_validation.rs` (test-only) and `scripts/validate_flight_plan.py`
check the flight planning end to end, the way a flight day uses it:

1. **Planner.** The station's solver (`apogee_planner::solver::solve`) plans the fill for a
   target apogee on a **forecast**, with the station's limits (Launch mass window 4-9 kg,
   fill tolerance 0.07 kg, 750 psi) and the chosen motor model.
2. **Plan.** The plan's fill is flown as a flight plan: the nominal trajectory, the
   apogee band (the solver's σ) and the 95 % landing ellipse of the flight plan's own
   Monte Carlo (`flight_plan::monte_carlo` with `flight_plan::sigmas`, 50 samples).
3. **"Actual" flight.** The same fill flies on the day's **true** weather with the motor,
   drag and recovery as they really were — variations the planner does not know — and
   gusts.
4. **Compare.** Apogee, target miss, time to apogee, the ascent trajectory, the landing
   point and time, and whether the truth fell inside the predicted band and ellipse.
5. **Loss of signal.** The signal is cut along every actual flight (8 s before apogee,
   5 s after, 35 % and 80 % of the way down) and the landing estimate is compared with the
   truth, from the forecast alone and with the winds the flight measured up to the cut
   (docs/flight-plans.md, "In-flight data").
6. **Replay** of what the station has recorded (below).

Nothing here touches hardware, serial ports or the network; everything runs locally.

## Running it

```
python3 scripts/validate_flight_plan.py                         # 24 scenarios, station engine, physics motor
python3 scripts/validate_flight_plan.py --engine flightsim --cases 12
python3 scripts/validate_flight_plan.py --engine both --report /tmp/validation.json
python3 scripts/validate_flight_plan.py --motor scaling --seed 7 --samples 24
python3 scripts/validate_flight_plan.py --data /path/to/station/data    # also replay a station's records
python3 scripts/validate_flight_plan.py --engine flightsim --cases 8 --motor scaling --write-sample
```

`--debug` uses the debug build (it compiles in under a minute; the release build's fat LTO
takes much longer, the runs are faster). The report (`--report`) holds the summary, every
case and the replay. The Rust side is `cargo test -p groundstation_backend
flight_validation::tests::cli -- --ignored --nocapture`, configured by `GS_VALIDATION_*`
(see `flight_validation/tests.rs`).

Every `cargo test` also runs (`flight_validation::tests`):

- `plans_validate_against_the_station_engine`: 10 scenarios (scaling motor) end to end;
  every plan solves, apogee RMS under 15 %, landing error median under 500 m, the truth
  within the 2σ band in at least 80 % and inside the 95 % ellipse in at least 70 % of
  cases, and the measured winds never worsen the median drogue-phase LOS estimate;
- `the_flightsim_sample_stays_within_its_errors`: the committed flightsim.py sample
  (`fixtures/flightsim_sample.json`, 8 cases: scenarios, planned fill and the flightsim
  truth): the plan flown now must stay within 10 % apogee RMS, 600 m median landing error
  and 400 m median ascent-track RMS of the independent truth, so a model change that moves
  the predictions away from it fails;
- `recorded_flights_and_fires_replay`: every IGT mock flight's apogee within 3 % from its
  own conditions, the archive fires within 15 % of the physics motor.

## Scenarios

`flight_validation::scenarios(n, seed)`, deterministic per seed, at the IREC/SA Cup pad
(31.758, −102.046, 890 m):

| | True day | Forecast (the planner's) |
|---|---|---|
| surface temperature | uniform 0-35 °C | + N(0, 1.5 °C) |
| surface pressure | standard for the site + N(0, 600 Pa) | + N(0, 150 Pa) |
| surface wind | 1-9 m/s from anywhere | + N(0, 1.5 m/s), + N(0, 15°) (shared by every level) |
| winds aloft (500 m-4 km) | growing ×1.3-2.5 by 4 km ± 1.5 m/s, veering 6° ± 10° per level | per level + N(0, 1 m/s), + N(0, 8°) |
| temperatures aloft | −6.5 °C/km, a 4-8 °C inversion at 500 m one day in four | + the surface error |
| humidity | 10-80 % | the same |
| gusts | σ 0.5 + 0.15 × wind (Gauss-Markov, τ 2 s) | the snapshot's gust σ |

Unmodelled variations of the actual flight: N2O temperature N(0, 3 °C) off the surface
(the planner assumes the surface temperature), the fill cutoff N(0, 0.035 kg) within
±0.07 kg, impulse N(0, 5 %), drag N(0, 3 %), drogue and main rates N(0, 5 %) each, the main
altitude N(0, 10 m), the drogue delay N(0, 0.3 s). Target apogee uniform 2000-3200 m.

## Engines

- **station** (`truth_station`): the planner's flight model with the true weather, the
  variations and Gauss-Markov gusts in the ascent and the descent (`flight::Gusts`).
- **flightsim** (`tools/flight_profile/validation_truth.py`): the harness exports each job
  (the true atmosphere, winds aloft and gusts, drag and recovery, and the motor's actual
  thrust and propellant curves) and `flightsim.py` flies it with its full descent:
  ejection and opening shocks, line stretch, the main's deployment lag, canopy swing,
  touchdown. It is the model behind the firmware simulator's flight profile and the IGT
  mock flights, independent of the planner's Rust code. `flightsim.py` gained winds aloft
  (`environment.wind_levels`), the sea-level pressure (`p_sl_pa`) and the drag table
  (`aero.cd_mach`) for this; without them it flies as before (the planner reference fixture
  is unchanged).

## Results (2026-12-01, seed 1, 24 scenarios, physics motor, 50 Monte Carlo samples)

| | station engine | flightsim engine |
|---|---|---|
| solved | 23 / 24 (one target above the reach) | 23 / 24 |
| apogee error (predicted − actual) | mean +20 m, RMS 127 m (5.3 %), p95 \|x\| 221 m | mean +23 m, RMS 129 m (5.4 %), p95 \|x\| 237 m |
| target miss (actual − target) | RMS 128 m, p50 \|x\| 89 m | RMS 129 m, p50 \|x\| 100 m |
| time to apogee | RMS 0.52 s | RMS 0.52 s |
| ascent track RMS (1 Hz, to apogee) | p50 85 m | p50 85 m |
| landing error (plan's nominal) | p50 241 m, p95 505 m | p50 249 m, p95 466 m |
| landing time | RMS 7.0 s | RMS 7.9 s |
| apogee within the plan's 1σ / 2σ | 100 % / 100 % | 100 % / 100 % |
| landing inside the 95 % ellipse | 91 % | 96 % |
| LOS landing error, cut in the drogue (forecast / with measured winds) | p50 206 → 137 m | p50 223 → 135 m |
| LOS landing error, cut under the main | p50 51 → 17 m | p50 48 → 27 m |

With the impulse-scaling motor (seed 7, 10 scenarios) the apogee RMS is 10.4 %: that model
has no N2O temperature physics beyond the vapour pressure, so a tank 3 °C off the surface
moves the burn more than the physics motor predicts; the physics motor (the default) halves
the error. The flightsim engine agrees with the station engine within a few metres in every
statistic, which supports the station's simpler terminal-velocity descent for the landing.

What the numbers say:

- **The apogee band is conservative.** Every actual apogee fell inside the plan's 1σ
  band, which is ±500-800 m because the motor's impulse σ is 10 % from a single fire. The
  scenarios inject 5 % impulse scatter; if real fires repeat that well, the band will
  narrow as the fire archive grows and the model learning (docs/model-learning.md) fits
  the condition dependence.
- **The landing ellipse is about right** (91-96 % inside a 95 % ellipse).
- **The in-flight winds pay off**: the measured layers cut the median LOS landing error by
  a third under the drogue and by half or more under the main, where the forecast's error
  is shared across heights. Cuts in the coast are unchanged (no canopy drift yet).
- **The largest apogee errors** are days where the N2O was several degrees warmer than the
  air and the impulse 10 % high together: a measured tank temperature (the planner's tank
  temperature override) removes the first.

## Replay

`flight_validation/replay.rs`:

- **IGT mock flights** (`test-data/igt/*`: the FC SD barometer and GPS files
  `tools/flight_profile` generated): the station's prediction from each flight's own
  conditions (motor impulse, wind, standard atmosphere) against the recording.

  | Dataset | Apogee error | Landing error | LOS cuts: forecast / with measured winds (m) |
  |---|---|---|---|
  | nominal_10k | −1.7 m | 39 m | coast 15/15, drogue 40/40 and 29/29, main 8/18 |
  | measured_motor | +3.0 m | 126 m | coast 101/101, drogue 22/22 and 12/27, main 10/9 |
  | high_wind (9 m/s, 3 m/s gusts) | −18.2 m | 179 m | coast 181/181, drogue 75/75 and 68/123, main 28/36 |
  | early_apogee_noise | +6.9 m | 197 m | coast 108/108, drogue 49/49 and 30/31, main 7/25 |
  | off_nominal (main at 300 m) | +8.0 m | 254 m | coast 189/189, drogue 140/140 and 139/153, main 15/42 |

  The mocks fly exactly the forecast's mean wind, so the measured winds can only add the
  gusts' noise there (tens of metres); the generated scenarios, where the forecast is
  wrong, show the gain. The weight each measured layer gets is set by the gusts against
  the forecast's σ for that reason.
- **Test fires**: each accepted archive fire's impulse from the physics motor at its fill,
  N2O temperature and pressure (2026-11-16: 9192 N·s measured, 9229 N·s, +0.4 %, in-sample:
  the motor is fitted to it). With two or more fires the scaling fit is also shown
  leave-one-out.
- **A station's data** (`--data`): its fire archive's accepted fires and its accepted
  flight records (docs/model-learning.md) against the predictions they kept. There is no
  recorded real flight on this workstation yet; the first one the station records will
  appear here once accepted.
