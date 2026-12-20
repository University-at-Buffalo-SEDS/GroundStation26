# Load-cell FFT analysis

After a test fire or a flight, the station analyses each stand load cell over
a window of the recording. It shows:

- the spectrum, at fine and even frequency steps;
- the dominant peaks, with the ones that are likely the stand or structure
  ringing flagged;
- a spectrogram over the burn;
- the quiet, burn and tail spectra side by side;
- the derived thrust with a zero-phase filter, and its effect on the burn
  values.

The **recommended filter is on by default**. Custom FFT runs and an export ZIP
work on the same data.

It works on recorded data only (any replay source: event captures, the fire
archive's `fire.*`, merged SD sources, rolling ranges). It never reads the
live cache, never sends a command or radio traffic, never touches launch,
ABORT, valve or deployment logic, and never changes a recording: filtered
series are separate, labelled copies. It writes only the analysis' own
settings and saved runs for one recording (section 7). The burn report and
the fire archive are not changed by a filter.

Code:

- `backend/src/flight_review/oscillation.rs` (analysis);
- `oscillation/recommend.rs` (recommended filter), `custom.rs` (custom runs),
  `export.rs` (ZIP), `report.rs` (CSV, report.html), `store.rs` (saved
  settings and runs), `routes.rs`.

All signal processing is the station's shared `backend/src/spectral/`
([fft-analysis.md](fft-analysis.md): windows, scaling, estimates and the
FlightForge alignment notes). The app shows the analysis in the motor &
flight summary of a recording (Seds-Ground-Station-Frontend
`flight/oscillation_view.rs`).

## 1. Data

- **Channels.** The thrust cell (KG1000) and the fill cell (KG50), in kg,
  merged as the burn report merges them. The DAQ SD launch file comes first,
  then an HTFP SD file, the DAQ's telemetry, and last the HTFP live stream
  (`burn_report::Inputs`). Each channel's `sources` names where its samples
  came from.
- **Span.** −10 s to +30 s from the ignition reference (the burn report's
  window). The ignition reference and the burn end come from the burn
  report's own detection and thrust computation over the same data.
- **Over-range samples** (±Inf markers) are left out and bridged.
  `over_range_samples` counts them.
- **Sample rate** comes from the timestamps.
  - When every step is within 1 % of the median step, the samples are used as
    recorded at 1 / median step.
  - Otherwise, the rate is 1 / the mean step leaving out gaps. This covers a
    600 Hz converter on a millisecond clock, telemetry fill and gaps. The
    samples are linearly interpolated onto that grid, `resampled` is true and
    a note says so. Gaps longer than 3 steps are bridged by straight lines
    (`gaps`, `max_gap_s`).

## 2. Spectrum

The analysis spectrum of each channel over the chosen window is one
periodogram:

- linear detrend;
- **4-term Blackman-Harris** window (Rylan: chosen for 24-bit data);
- zero-padded to four times the window's samples;
- served as sine amplitude in kg: a 1 kg sine reads 1 kg.

It is served **held at its highest in even steps** of 0.1 Hz, or of the true
resolution when that is coarser, from 0 Hz to the Nyquist frequency. Each
point is the highest bin within half a step, so no peak is lost.

Each channel serves:

| field | what |
| --- | --- |
| `window_name` | the window |
| `detrend` | the detrend |
| `fft_size` | the transform length |
| `resolution_hz` | fs / samples |
| `enbw_bins` | the window's ENBW |
| `effective_resolution_hz` | ENBW × resolution |
| `window_width_hz` | the window's half-power main lobe |
| `step_hz` | the served step |

The UI shows ENBW and the effective resolution. A window under 16 samples has
no spectrum, and `error` says why.

- `spectrum_filtered`: the same, of the filtered copy.
- `window_spectra`: the quiet, burn and tail spectra at 0.2 Hz steps (or
  their resolution), for the per-window view.
- `spectrogram`: from 1 s before ignition to 2 s after the burn end. It uses
  0.5 s Blackman-Harris windows with 75 % overlap, in dB:
  `{times_s, freqs_hz, db[column][row], db_min, db_max, window, segment_s,
  overlap, resolution_hz, enbw_bins}`, at most 200 rows × 240 columns.

**Windows** (s from the ignition reference; served with labels in
`windows`):

| id | label | span |
| --- | --- | --- |
| `pre` | Before ignition (quiet) | −5.0 to −0.2 s |
| `burn` (default) | Burn | 0 to the burn end |
| `tail` | Tail-off | burn end − 1 s to burn end + 2 s |
| `custom` | Custom | `custom_from_s` to `custom_to_s`, within −10 to +30 s |

## 3. Peaks and stand resonances

Peaks are found as described in [fft-analysis.md](fft-analysis.md) ("Peaks").
The thresholds are saved with the settings (`thresholds`):

| threshold | default | meaning |
| --- | --- | --- |
| `min_hz` | 3 | no peaks below |
| `max_hz` | null | no peaks above; null: 95 % of Nyquist |
| `prominence_db` | 14 | height above the local median (about 5×, FlightForge's rule; a single periodogram's noise passes 10 dB about once in a thousand bins) |
| `floor_halfwidth_hz` | 5 | the local median spans ± this (at least eight main lobes) |
| `max_peaks` | 10 | the peak table's length |
| `resonance_q` | 8 | a peak this sharp ... |
| `narrow_widths` | 2 | ... and at most this many window main lobes wide is **narrow** |
| `reference_prominence_db` | 6 | in the reference window, a peak this prominent counts as present |
| `match_tolerance_pct` | 3 | same frequency: within this, and at least two effective resolution steps |
| `impulse_change_limit_pct` | 1 | the filtered impulse changing more than this is flagged |
| `notch_bandwidth_factor` | 2 | notches are recommended only above this × the thrust's bandwidth |
| `lowpass_bandwidth_factor` | 8 | the recommended low-pass sits at this × the bandwidth (at least 4) |
| `broadband_share` | 0.02 | ... when the ripple left is above this share of the peak load |

Each peak has `freq_hz`, `amplitude`, `floor`, `prominence_db` (height above
the local median), `width_hz`, `excess_width_hz` (beyond the window's own
lobe), `q`, `q_lower_bound`, `narrow`, `in_reference_window`,
`likely_stand_resonance`, `notched` (a notch of the applied filter is on it),
`suggested_notch` and `reasons`.

A peak is a **likely stand resonance** when it is narrow, or when it is also
present in the reference window: the quiet window, or the burn when the quiet
window is analysed. A peak's suggested notch has a bandwidth of twice its
excess width, and at least four effective resolution steps; Q is 2 to 50.

## 4. Filter

`settings.mode`:

- **`auto` (default, shown as "Recommended")** applies the recommendation:
  - **Thrust bandwidth**: 0.35 / the faster of the 10–90 % rise and 90–10 %
    fall of the thrust cell's 0.1 s average
    (`recommended.envelope_bandwidth_hz`).
  - **Notches**: one per likely stand resonance in the *burn* window, of
    either cell, above `notch_bandwidth_factor` × that bandwidth (at least
    `min_hz`). The burn window is used whichever window is shown, so the
    recommendation does not move with the view.
  - **Low-pass**: after the notches, the RMS ripple in the middle of the burn
    (20 to 80 %, faster than 0.5 s) is measured. When it is above
    `broadband_share` of the peak load, the recommendation adds a low-pass at
    `lowpass_bandwidth_factor` × the bandwidth. That is never under 4× the
    bandwidth, never over 0.4 × the sample rate, and always above twice the
    bandwidth, so the thrust's own edges and impulse are kept.
  - `recommended` holds `{notches, lowpass_hz, envelope_bandwidth_hz,
    notch_from_hz, ripple_kg, reasons}`.
  - When nothing qualifies, nothing is filtered and a note says so.
- **`off`**: nothing filtered. The spectrum and peaks are still shown.
- **`manual`**: the `notches` (at most 8, `freq_hz`, `q` 0.5 to 200) and
  `lowpass_hz` in the settings. At least one is needed.

The filters are applied as follows:

- They are zero-phase RBJ notches and a 2nd-order Butterworth low-pass, run
  forward and backward over the whole span.
- They apply to both cells. A filter at or above a channel's Nyquist
  frequency is left out for that channel, with a note.
- `applied` says whether anything was filtered.
- `filter_label` shows the filter as text ("Notch 37.0 Hz (Q 20), low-pass
  80.0 Hz").
- `mode_label` is "Recommended", "Off" or "Manual".

**Derived values** (`derived`) are peak thrust, total impulse, burn time and
average thrust. Each is computed by the burn report's thrust computation from
the unfiltered and from the filtered cells, with the change.

- `impulse_change_pct` repeats the impulse change for the "applied" line.
- A change above `impulse_change_limit_pct` carries a `flag`.
- `thrust_raw` and `thrust_filtered` are the two curves.
- Each channel's `raw` and `filtered` are the window's samples (min/max
  thinned to 4000 points).

## 5. Exports

- `GET .../oscillation/export.csv` gives the analysis as CSV:
  - `#` header lines: source, window, settings, who saved, mode, filter,
    impulse change, and per channel n, rate, FFT size, window, detrend, step,
    resolution, ENBW and effective resolution;
  - then the `derived`, `peak`, `spectrum` (raw and filtered) and `series`
    sections.
- `GET .../oscillation/export.zip` (the app's **Export analysis**) contains:

  | file | what |
  | --- | --- |
  | `README.txt` | what each file is, the scaling, and the saved runs |
  | `report.json` | the analysis as served |
  | `fft.csv` | **every bin** of each cell's analysis spectrum, raw and filtered, amplitude and PSD. The header has n, rate, FFT size, window, detrend, step, resolution, ENBW and coherent gain |
  | `readings-<sensor>.csv` | the readings used, s from ignition, with source (`board SD (DAQ)`, `network telemetry`, …) and its id |
  | `readings-<sensor>-resampled.csv` | the uniform grid the FFT used, with the filtered copy |
  | `thrust.csv` | thrust from the cleaned and from the filtered cells, with the filter settings |
  | `burn-curve.csv` | the burn curve in effect (filtered when applied) |
  | `spectrogram-<sensor>.csv` | dB per time and frequency |
  | `runs/NN-<label>.csv` | each saved custom run, every bin |

- The motor download (`.../motor_export`) carries `loadcell_oscillation.csv`,
  `.json` and a report.html section when settings are saved.

## 6. Custom FFT runs

`POST .../oscillation/fft` (view permission) runs one FFT on the recording
without running the whole analysis again. Body `RunSpec`, every field
optional (defaults in brackets):

| field | values |
| --- | --- |
| `label` | legend text (made from the settings) |
| `signal` | `kg1000`, `kg50`, `chamber`, `tank` (`kg1000`) |
| `source` | `merged` (SD and network, as the burn report merges them), `sd` (board SD samples only), `network` (telemetry and the HTFP live stream only) (`merged`) |
| `range` | `pre`, `burn`, `tail`, `custom` with `from_s`, `to_s` (`burn`) |
| `window` | `blackman_harris`, `blackman_nuttall`, `hann`, `hamming`, `flat_top` (HFT90D), `rectangular`; advanced `blackman_harris_7`, `kaiser` (`kaiser_beta`, 12), `dolph_chebyshev` (`sidelobe_db`, 120) (`blackman_harris`) |
| `method` | `single`, `welch` (`segment_s` 1, `overlap_pct` 50), advanced `multitaper` (`nw` 4, `tapers` 7, `weighting` `adaptive`, `eigenvalue` or `unweighted`) (`single`) |
| `pad` | 1 to 8 (4) |
| `detrend` | `none`, `mean`, `linear` (`linear`) |
| `scale` | `amplitude`, `psd` (linear or dB is the UI's display choice) |
| `confidence_pct` | advanced: chi-squared band, 50 to 99.9 (none) |
| `adc_bits`, `adc_span` | advanced: the ADC floor line, bits (24) over a full-scale span in the signal's unit (none) |
| `pre_floor` | advanced: the measured pre-ignition floor (false) |
| `cross_signal` | advanced: cross-spectrum against a second signal (none) |
| `zoom_from_hz`, `zoom_to_hz`, `zoom_points` | advanced: zoom FFT over a band (none, 2001 points) |

The answer `RunResult` holds:

- `label`, `signal_label`, `unit`, `value_unit` (`kg` or `kg²/Hz`),
  `source_label`, `sources`, `from_s`, `to_s`, `resampled`;
- `plan`: `{samples, sample_rate_hz, segment, hop, averages, fft_size, bins,
  resolution_hz, enbw_bins, effective_resolution_hz, step_hz, coherent_gain,
  half_power_bins, dof, window, method, detrend}`;
- `spectrum`: `[Hz, value]`, peak-held to at most 8000 even steps
  (`display_step_hz`);
- `confidence`: `{level_pct, dof, lower, upper}`, factors on the value;
- `adc_floor`: `{bits, span, lsb, rms, value}`;
- `pre_floor`: `[Hz, value]`;
- `cross`: `{other_key, other_label, other_unit, transfer_unit, threshold,
  averages, effective_averages, coherence, phase_deg, transfer}`;
- `zoom`: `{from_hz, to_hz, step_hz, resolution_hz, enbw_bins, spectrum}`;
- `notes`.

Impossible settings get 400 (invalid) or 422 (for example, a segment longer
than the range, a source the recording does not hold, or coherence with one
average), with the reason.

Before running:

- `POST /api/flight_review/fft_plan` takes `{spec, sample_rate_hz, samples}`
  and answers the `plan` or 422 with the reason. It reads no recording. The
  form shows the resolution, averages and bins from it.
- The analysis' `fft` lists what runs can use:
  - `signals[]`: `{key, label, unit, sources[]: {id, label, available,
    reason, sample_rate_hz, from_s, to_s, samples}}`;
  - `windows[]`: `{id, label, advanced, coherent_gain, enbw_bins,
    half_power_bins, parameter}`;
  - `max_points` and `defaults`.

`GET .../oscillation/fft.csv?spec=<RunSpec JSON>` downloads a run's CSV:

- **every bin**, with `freq_hz, amplitude, psd`, and the PSD band, the
  pre-ignition floor and the coherence, phase and transfer columns when
  asked;
- then the zoom section;
- every setting in the `#` header: n, rate, method, window, detrend, segment,
  overlap, averages, FFT size, step, resolution, ENBW, effective resolution,
  coherent gain, dof, scaling, band, ADC floor and cross signal.

**Saved runs** stay with the recording:

- `PUT .../oscillation/runs` (body `RunSpec`, administrator) saves a run.
  Only a run the recording can compute is saved, at most 24, logged.
- `DELETE .../oscillation/runs/{run}` (administrator) removes one.
- Both answer `{runs: [{id, spec, saved_by, saved_ms}]}`.
- The analysis serves them in `runs`. The app recomputes them to overlay
  them, and the ZIP carries each one's CSV.

## 7. Routes and permissions

All are under `/api/flight_review/recording/{id}/oscillation`:

| route | permission |
| --- | --- |
| `GET` | view |
| `POST /preview` | view (nothing saved) |
| `PUT /settings` | admin |
| `GET /export.csv`, `GET /export.zip` | view |
| `POST /fft`, `GET /fft.csv` | view |
| `PUT /runs`, `DELETE /runs/{run}` | admin |

`POST /api/flight_review/fft_plan` needs view permission.

- **Admin** routes need Settings access `loadcell_oscillation` (section
  `flight`, `admin`, confirmation required). Others get 403.
- Settings and runs are stored in
  `<data>/loadcell_oscillation/<id>-<hash>.json` (never in the recording) and
  are remembered per fire or recording. Saving settings keeps the runs, and
  saving a run keeps the settings.
- Every analysis has `can_save` (the app hides the save controls without
  it), `settings_origin` (`saved`, `default`, `request`) and `saved`.
- 422 when the recording holds no burn; 404 for an unknown recording.

Settings body (every field optional):

```json
{"window": "burn", "custom_from_s": null, "custom_to_s": null,
 "mode": "auto", "notches": [{"freq_hz": 37.0, "q": 12.0}],
 "lowpass_hz": null, "thresholds": {"prominence_db": 14.0}}
```

## 8. Tests

Synthetic data only. `spectral/tests.rs`, `estimate_tests.rs` and
`advanced_tests.rs` cover:

- FFT and any-length DFT against a direct DFT;
- a 1 N sine reads 1 N with every window, and a flat-top between bins;
- window gain, ENBW, main lobe and highest sidelobe against FlightForge's
  reference figures (Harris, Nuttall, Albrecht, Heinzel), at 4096 periodic
  samples;
- Parseval for every window, single and Welch, and the amplitude–PSD
  identity;
- χ² quantiles against Abramowitz & Stegun (as FlightForge), Welch dof and
  band coverage;
- refusals;
- multitaper amplitude and variance (about 1/K) for every weighting, the
  DPSS concentrations for NW = 4, and adaptive weights keeping the floor
  next to a strong line;
- DPSS orthonormality and concentration;
- coherence of 1 for identical signals and about 0 for independent noise,
  plus the phase of a delay and |H| = 2;
- the zoom FFT resolving 40.0 and 40.3 Hz;
- the ADC floor arithmetic (FlightForge's 24-bit figures), and measured
  rounding noise matching it;
- the coherence threshold figures;
- Dolph-Chebyshev sidelobes at their level;
- the Q of a damped ring from its excess width.

`oscillation/tests.rs`, `custom_tests.rs` and `export_tests.rs` cover:

- a 37 Hz oscillation found, recommended and notched by default, keeping the
  impulse;
- Off and Manual;
- a broad ripple getting a low-pass above the bandwidth;
- the stand flag from the quiet window;
- resampling, short windows, quiet stands, and untouched recordings;
- every window, method and scale in custom runs, with refusals and advanced
  options;
- the CSV headers;
- the saved runs store;
- the ZIP's files and headers;
- the routes' permissions.
