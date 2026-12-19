# Load-cell oscillation review

After a test fire or a flight, the station can show the spectrum of each
stand load cell over a window of the recording, list the dominant
oscillation peaks, flag the ones that are likely the stand or structure
ringing, and filter them out of a derived thrust so their effect on the
burn values can be seen.

It works on recorded data only (any replay source: event captures, the
fire archive's `fire.*`, merged SD sources, rolling ranges). It never
reads the live cache, never sends a command, never changes station state,
and never changes a recording: the filtered series is a separate,
labelled copy next to the raw one. The only thing it writes is the
review's own settings for one recording (section 4).

Code: `backend/src/flight_review/oscillation.rs` (analysis),
`oscillation/dsp.rs` (signal processing), `oscillation/routes.rs` (routes
and saved settings). The app shows it in the motor & flight summary of a
recording (Seds-Ground-Station-Frontend `flight/oscillation_view.rs`).

## 1. Data

- **Channels.** The thrust cell (KG1000) and the fill cell (KG50), in kg,
  merged as the burn report merges them: the DAQ SD launch file first,
  then an HTFP SD file, the DAQ's telemetry, then the HTFP live stream
  (`burn_report::Inputs`). Each channel's `sources` names where its samples
  came from.
- **Span.** −10 s to +30 s from the ignition reference (the burn report's
  window); the ignition reference and the burn end come from the burn
  report's own detection and thrust computation over the same data.
- **Over-range samples** (±Inf markers) are left out and bridged by the
  interpolation; `over_range_samples` counts them.
- **Sample rate** comes from the timestamps. When every step is within 1 %
  of the median step the samples are used as recorded and the rate is
  1 / median step. Otherwise (a 600 Hz converter on a millisecond clock, a
  stretch filled from 50 Hz telemetry, gaps) the rate is 1 / the mean step
  leaving out gaps (steps over 3 median steps), the samples are linearly
  interpolated onto that uniform grid, `resampled` is true and a note says
  so. Gaps are bridged by straight lines (`gaps`, `max_gap_s`). Stretches
  filled from a slower source hold no content above their own Nyquist
  frequency (a note says so when a channel mixes sources).

## 2. Spectrum

Welch's method on the chosen window of each channel:

- segments of a power-of-two length with 50 % overlap, each linearly
  detrended and multiplied by a periodic Hann window, then a real FFT
  (a radix-2 FFT in `dsp.rs`; no FFT crate is needed, so offline and
  `--locked` builds are unaffected);
- the bin powers are averaged over the segments and served as sine
  amplitudes in kg: a sine of amplitude A on a bin centre reads A
  (scale 2 / Σw, 1 / Σw at 0 Hz and Nyquist);
- **segment length:** from the wanted resolution when the settings give
  one (`resolution_hz`: the power of two at or above sample rate /
  resolution), else the largest power of two that fits about seven
  segments in the window (window samples / 4); 32 to 16384 samples and
  never more than the window;
- **resolution** (`resolution_hz`) is the bin spacing, sample rate /
  segment; `segment_samples` and `segments` are served with it. A window
  with fewer than 32 samples has no spectrum and the channel's `error`
  says why.

**Windows** (s from the ignition reference; the station serves the list
with labels in `windows`):

| id | label | span |
| --- | --- | --- |
| `pre` | Before ignition (quiet) | −5.0 to −0.2 s |
| `burn` (default) | Burn | 0 to the burn end (5 % of peak thrust) |
| `tail` | Tail-off | burn end − 1 s to burn end + 2 s |
| `custom` | Custom | `custom_from_s` to `custom_to_s`, within −10 to +30 s |

## 3. Peaks and stand resonances

Thresholds are part of the saved settings (`thresholds`); defaults:

| threshold | default | meaning |
| --- | --- | --- |
| `min_hz` | 3 | no peaks below (the thrust curve's own shape fills the lowest bins) |
| `max_hz` | null | no peaks above; null: 95 % of Nyquist |
| `prominence_db` | 10 | a peak stands this far above the noise floor |
| `floor_halfwidth_hz` | 5 | the noise floor is the running median of the spectrum over ± this (at least 8 bins each side) |
| `max_peaks` | 8 | at most this many peaks, most prominent first |
| `resonance_q` | 8 | a peak this sharp (Q = f / half-power width) ... |
| `narrow_bins` | 3 | ... and at most this many bins wide is **narrow** |
| `reference_prominence_db` | 6 | in the reference window a peak this prominent counts as present there |
| `match_tolerance_pct` | 3 | same frequency: within this many percent, and at least 2 bins |
| `impulse_change_limit_pct` | 1 | the filtered impulse changing more than this is flagged |

A peak is a local maximum of the amplitude spectrum within `min_hz` to
`max_hz` standing `prominence_db` above the floor. Peaks closer than 3
bins keep the strongest only (one Hann main lobe). The frequency and
amplitude are refined by a log-parabolic fit through the three top bins;
the width is where the amplitude falls to 1/√2 of the peak (half power),
linearly interpolated (null when that does not happen within the floor
window, and then no Q).

**Likely stand resonance** when either:

- the peak is **narrow** (Q ≥ `resonance_q` and width ≤ `narrow_bins`
  bins): structures ring at sharp frequencies, combustion noise is broad;
- or it is **also present in the reference window**: the quiet window
  before ignition when the burn, tail or a custom window is analysed (a
  tap test or a stand that was already ringing), the burn when the quiet
  window is analysed.

Each peak carries `reasons` (shown as given) and a `suggested_notch`:
centred on the peak, with a −3 dB bandwidth of twice the peak's half-power
width (at least two bins), Q 2 to 50. `suggested_notches` collects one per
likely stand resonance across the channels (the app's default choice).

## 4. Filter and derived values

- **Filters:** zero-phase notches (RBJ biquad, `freq_hz`, `q`: the −3 dB
  bandwidth is f / q) and/or a second-order Butterworth low-pass
  (`lowpass_hz`), all run forward then backward (`filtfilt`: zero phase,
  squared magnitude, so a low-pass is fourth order), over the whole span,
  with odd-reflection padding and steady-state start so the burn sees no
  edge transient. They apply to both cells; a filter at or above a
  channel's Nyquist frequency is left out for that channel with a note.
  At most 8 notches.
- **Raw vs filtered:** each channel's `raw` (the window's samples on the
  uniform grid) and `filtered` (the filtered copy) for the overlay, and
  `spectrum_filtered`. Long windows keep each bucket's lowest and highest
  sample (at most 4000 points), so an oscillation's envelope survives.
- **Derived values** (`derived`): peak thrust, total impulse, burn time
  and average thrust, computed by the burn report's thrust computation
  (`burn_report/thrust.rs`) once from the unfiltered and once from the
  filtered cells (both on the same uniform grid, so only the filter
  differs), with the change and the change in percent. The impulse
  changing by more than `impulse_change_limit_pct` (1 %) carries a
  `flag`: removing an oscillation barely changes the impulse, so a larger
  change means the filter removes more than oscillation. `thrust_raw` and
  `thrust_filtered` are the two thrust curves (s, N).
- The burn report and the fire archive are not changed by a filter.

## 5. Routes

All under `/api/flight_review/recording/{id}` (`{id}` a replay source id):

- `GET .../oscillation` (view permission): the review with the
  recording's saved settings (`settings_origin: "saved"`, `saved:
  {saved_by, saved_ms}`), else the defaults (`"default"`).
- `POST .../oscillation/preview` (view permission), body: settings. The
  review with them (`"request"`); nothing is saved. `saved` still names
  the saved settings when there are some.
- `PUT .../oscillation/settings`, body: settings. An administrator
  (Settings access `loadcell_oscillation`, section `flight`, `admin`,
  confirm required); others get 403. Settings the recording cannot be
  reviewed with are refused (400 invalid, 422 e.g. no burn). Saved to
  `<data>/loadcell_oscillation/<id>-<hash>.json` (never into the
  recording), logged to the message log, and answered with the review.
- `GET .../oscillation/export.csv` (view permission): the review with the
  saved settings (else the defaults) as CSV: `#` header lines (source,
  window, settings JSON, who saved, filter, notes), then `derived`,
  `peak`, `spectrum` and `series` (raw and filtered) sections.
- The motor download (`.../motor_export`) carries `loadcell_oscillation.csv`,
  `loadcell_oscillation.json` and a "Load-cell oscillation" section in
  `report.html` when the recording has saved settings. Replay bundles do
  not (their exports stay reproducible).

Every reply has `can_save` (the caller may save: the app hides, not
disables, the save controls otherwise), the served `windows`, `window`,
`reference_window`, channel `label`s and `unit`s, `filter_label`, and
`notes`. 422 with `error` when the recording holds no burn or no load-cell
data; 404 for an unknown recording.

Settings body (every field optional; defaults as above):

```json
{"window": "burn", "custom_from_s": null, "custom_to_s": null,
 "resolution_hz": null, "notches": [{"freq_hz": 37.0, "q": 12.0}],
 "lowpass_hz": null, "thresholds": {"prominence_db": 10.0}}
```

## 6. Tests

`oscillation/dsp_tests.rs` and `oscillation/tests.rs`, synthetic data
only: the FFT against a direct DFT; a 37 Hz sine on a made-up thrust curve
with noise is found within the resolution, flagged, and notching it moves
the impulse by under 0.5 %; a peak also ringing before ignition is
flagged as the stand; uneven (600 Hz on a millisecond clock) timestamps
are resampled and said so; a short window says why there is no spectrum;
silence and plain noise have no peaks; the recorded samples are never
changed (in memory and on disk); a filter above a channel's Nyquist is
left out; the impulse flag; saved settings per recording; the routes'
permissions (viewer and operator 403 on save, administrator saves).
