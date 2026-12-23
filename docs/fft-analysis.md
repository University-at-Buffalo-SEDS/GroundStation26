# FFT analysis: the station's spectral code

`backend/src/spectral/` is the station's one FFT and filter implementation.
The load-cell FFT analysis of a burn and its custom FFT runs
([loadcell-oscillation.md](loadcell-oscillation.md)) use it; nothing else
carries a second copy. It works on copies of recorded data only: it reads
no live data, sends no command and writes nothing.

| file | what |
| --- | --- |
| `spectral.rs` | radix-2 FFT and inverse, detrend (none, mean, linear), median, peak-held thinning |
| `spectral/czt.rs` | DFT of any length and the chirp-z zoom FFT (Bluestein) |
| `spectral/window.rs` | the windows and their corrections |
| `spectral/estimate.rs` | single periodogram, Welch, multitaper, chi-squared bands, spectrogram |
| `spectral/dpss.rs` | Slepian (DPSS) tapers |
| `spectral/cross.rs` | coherence, cross-spectrum phase, transfer function |
| `spectral/noise.rs` | ADC quantisation / noise floor |
| `spectral/peaks.rs` | peaks against a running-median floor |
| `spectral/filter.rs` | zero-phase notch and Butterworth low-pass biquads |
| `spectral/grid.rs` | a uniform time grid from recorded timestamps |

The FFT is in-house (radix-2, plus Bluestein for other lengths), so offline
`--locked` builds need no FFT crate.

## Windows

Every window is the **periodic** (DFT-even) form: the first `n` samples of
the symmetric window of `n + 1`. Cosine sums then have exact nulls at whole
bins and their published ENBW. **Dolph-Chebyshev alone is symmetric**: the
periodic form drops one of its end spikes and lets the sidelobes rise a few
dB. These are FlightForge's conventions (`flightforge_fire::spectral`, dev
`cce86fa`, docs/spectral.md), so the two give the same numbers for the same
data. Every correction is computed from the window's own samples, so a
parametric window is corrected exactly for its parameter. The figures below
are for 4096 samples, as the tests pin them.

| id | window | coherent gain | ENBW (bins) | −3 dB main lobe (bins) | highest sidelobe |
| --- | --- | --- | --- | --- | --- |
| `blackman_harris` (default) | 4-term Blackman-Harris | 0.359 | 2.004 | 1.90 | −92.0 dB |
| `blackman_nuttall` | 4-term Blackman-Nuttall | 0.364 | 1.976 | 1.87 | −98.2 dB |
| `hann` | Hann | 0.500 | 1.500 | 1.44 | −31.5 dB |
| `hamming` | Hamming | 0.540 | 1.363 | 1.30 | −42.7 dB |
| `flat_top` | flat-top HFT90D (Heinzel et al. 2002) | 0.210 | 3.883 | 3.84 | −90.2 dB |
| `rectangular` | none | 1.000 | 1.000 | 0.89 | −13.3 dB |
| `blackman_harris_7` (advanced) | 7-term Blackman-Harris | 0.271 | 2.632 | 2.48 | −180 dB |
| `kaiser` (advanced) | Kaiser, shape β (default 12) | from β | from β | from β | from β |
| `dolph_chebyshev` (advanced) | Dolph-Chebyshev, sidelobes at L dB (default 120) | from L | from L | from L | −L dB |

- **Coherent gain** `Σw / n`. A sine of amplitude A reads `2·|X| / Σw = A`.
- **ENBW** `n·Σw² / (Σw)²` bins. The one-sided PSD `2·|X|² / (fs·Σw²)`
  reads the true density of white noise, so Parseval holds.
- **Main lobe** is the half-power width of the window's own transform. It
  is measured on a 512-sample copy padded 64 times: in bins, the width
  hardly depends on the length. A steady sine's peak is exactly this wide.
- **Effective resolution** is `ENBW × fs / n`: roughly how close two equal
  peaks can be and still be told apart. Blackman windows give up some
  resolution (an ENBW of 2.0 bins against Hann's 1.5) for the sidelobe
  rejection that 24-bit load-cell data needs.

The Dolph-Chebyshev window is built as SciPy's `chebwin`: the Chebyshev
polynomial sampled in frequency and transformed back (with the
half-sample shift for even lengths), then scaled to a peak of 1. Kaiser
uses I0 by its power series.

## Estimates

Every estimate detrends each segment (none, mean or linear; linear is the
default), windows it, zero-pads it to exactly `segment × pad` points (pad 1
to 8, as FlightForge pads: a power of two goes through the radix-2 FFT, any
other length through Bluestein), and transforms it. It is served
both as **sine amplitude** and as **one-sided PSD**:

- amplitude `c·√⟨|X|²⟩ / √⟨(Σw)²⟩`, in the signal's unit;
- PSD `c·⟨|X|²⟩ / (fs·⟨Σw²⟩)`, in unit²/Hz;
- `c` = 2, except 1 at 0 Hz and at the Nyquist frequency (an even
  transform only); `⟨⟩` is the mean over segments, or the weighted
  combination over tapers for multitaper;
- for every method, `A²/2 = PSD × ENBW_Hz` at a sine, and the PSD summed
  over frequency gives the window-weighted mean square (Parseval). Both are
  tested for every window.

Methods:

- **single**: one periodogram over the whole range. The analysis spectrum
  is this, with the default window and four-times padding (`4n` points).
- **welch**: segments of `segment` samples, stepping by `segment −
  round(overlap × segment)` (overlap 0 to 90 %), averaged. The equivalent
  degrees of freedom account for the overlap (Percival & Walden eq. 292b, as
  FlightForge): `ν = 2K / (1 + 2 Σ_{j=1}^{K−1} (1 − j/K) ρ(jD)²)`, where
  `ρ(l)` is the window's correlation with itself `l` samples later.
- **multitaper**: Thomson's method over the whole range, with `K` DPSS
  tapers of time-bandwidth `NW` (K at most 2·NW; 2·NW − 1 keeps every taper
  well concentrated). Each taper's concentration λ comes from its
  autocorrelation through the sinc kernel. The eigenspectra are combined
  with `weighting`:
  - `adaptive` (default, as FlightForge): Thomson's iterative weights
    `b_k = S/(λ_k·S + (1 − λ_k)·σ²)`, which stop the leakier higher tapers
    raising the floor next to strong lines; ν per bin is
    `2(Σb²λ)²/Σb⁴λ²`, and the plan serves its median;
  - `eigenvalue`: weighted by λ, `ν = 2(Σλ)²/Σλ²`;
  - `unweighted`: the plain mean, `ν = 2K`.

  The estimate's own width is `2·NW` bins.
- **confidence bands**: the PSD times `ν/χ²(ν, 1−α/2)` and `ν/χ²(ν, α/2)`;
  the amplitude times their square roots. χ² quantiles are found by
  bisection on the regularised incomplete gamma function, for any positive
  real ν, to about 1e-13 relative (as FlightForge). The band uses one ν for
  every bin; FlightForge halves ν at 0 Hz and Nyquist, and gives adaptive
  multitaper a band per bin.
- **spectrogram**: 0.5 s windows with 75 % overlap (the default window),
  linear detrend, no padding; amplitude in dB (20·log10 of the sine
  amplitude) at most 200 frequency rows (each the highest bin it covers)
  and 240 time columns (the step grows for long spans).

Refused with the reason (400/422): fewer than 16 samples, a segment longer
than the range, overlap above 90 %, padding outside 1 to 8, a transform
above 2²² points, NW outside 1 to 20, K above 2·NW, and coherence with
fewer than two averages.

## Cross-spectrum

Over Welch segments or multitaper tapers, with `Sxy = conj(X)·Y` (SciPy's
`csd` convention: the phase is positive when `y` leads `x`):

- magnitude-squared coherence `|Sxy|² / (Sxx·Syy)`: 1 where `y` follows `x`
  linearly, near 0 where they are unrelated. Below
  `1 − 0.05^(1/(n−1))` it is no better than none at 95 % (`threshold`),
  with `n = ν/2` the effective number of averages (`effective_averages`; as
  FlightForge, Welch overlap makes segments partly dependent);
- phase `arg Sxy` in degrees, always in (−180, 180] (−180 is written 180,
  also after rounding; the sign of a zero imaginary part differs between
  platforms, so this keeps the output identical on x86_64 and aarch64);
- transfer function magnitude `|H1| = |Sxy| / Sxx`, `y` per unit of `x`.

The second signal is put on the first one's grid by straight lines. A slower
second signal holds nothing above its own Nyquist frequency, and a note says
so. A combustion oscillation shows in the chamber pressure and the thrust
cell together, with high coherence. The stand ringing alone shows in the load
cells.

## Zoom FFT

The chirp-z transform evaluates the DFT of the windowed, detrended range at
`points` frequencies from `f1` to `f2` with any spacing. It samples a band
far finer than a plain FFT would, without padding the whole spectrum.
Scaled as the estimates are. Zooming does not improve the effective
resolution: two peaks closer than it still merge (a note says so for a very
narrow band).

## Noise floors

- **ADC floor** for a full-scale span (the signal's unit) and `bits`:
  one step `LSB = span / 2^bits`, quantisation RMS `LSB / √12`, one-sided
  PSD `RMS² · 2 / fs`, and the amplitude a bin reads from that noise alone
  `2 · RMS · √(ENBW / n)`. With 24 bits it is the ideal quantisation floor of
  a 24-bit ADC; entering its effective (noise-free) bits gives its noise
  floor instead. The station does not yet derive the span from the load-cell
  calibration; the form takes it.
- **Measured pre-ignition floor**: the same estimate of the same signal and
  source over the quiet window (−5 to −0.2 s). It is the median of the bins
  within ±5 Hz, which lines and spurs do not move, divided by the median of
  χ²ν/ν so it estimates the mean floor (a raw periodogram's median sits at
  ln 2 of its mean). For amplitude, the square root of that correction.
  This is FlightForge's `measured_floor`, run as a sliding band.

## Peaks

A peak is the highest point within one resolution step on each side, and
stands at least `prominence_db` above the median of the spectrum around it.
The median is taken over ±`floor_halfwidth_hz`, and at least eight main-lobe
widths. The frequency and amplitude come from a parabola through the log of
the three top points. The half-power width `w` is compared with the window's
own main lobe `w₀`. A peak wider than `1.1·w₀` (FlightForge's rule) has the excess width
`√(w² − w₀²)` and `Q = f / excess`. A narrower peak gets the lower bound
`Q ≥ f / w₀` (`q_lower_bound`), because a steady sine is exactly `w₀` wide.
Peaks closer than three main lobes keep the strongest only.

## Filters

RBJ-cookbook biquads: a notch (`f0`, `Q`: the −3 dB bandwidth is `f0/Q`) and
a second-order Butterworth low-pass. They are run forward and then backward
(zero phase, squared magnitude: the low-pass is fourth order overall). The
series is extended by its odd reflection over the slowest section's settling
time and started in steady state, so no edge transient reaches the burn.

## Aligning with FlightForge

FlightForge's spectral library (`crates/flightforge-fire/src/spectral/`, dev
`cce86fa`, docs/spectral.md) is the reference. The station matches its
definitions and scaling, and its tests pin the same reference numbers
(`spectral/estimate_tests.rs`, `advanced_tests.rs`):

- the amplitude spectrum reads the sine amplitude at the bin centre,
  `c·|X|/Σw`;
- the PSD is one-sided, in unit²/Hz, `c·|X|²/(fs·Σw²)`;
- ENBW is in bins, and `× fs/N` in Hz;
- windows are periodic, Dolph-Chebyshev is symmetric, and flat-top is HFT90D;
- zero padding is `k × N` points;
- the Welch step is `L − round(overlap·L)`, with Percival & Walden degrees
  of freedom;
- χ² quantiles come from the incomplete gamma function;
- DPSS uses Sturm bisection and inverse iteration, with concentrations from
  the sinc kernel, and adaptive multitaper weights by default;
- the coherence threshold uses `ν/2` averages;
- the quantisation floor is `q²/(6·fs)`;
- the measured floor is bias-corrected by the median of χ²ν/ν;
- a peak's Q is window-corrected and given only when its width is more than
  1.1 × the window's resolution.

Differences that remain:

- **Defaults**: the analysis uses Blackman-Harris (Rylan, msg409) with
  linear detrend and 4× padding. FlightForge's library defaults are Hann,
  mean detrend for multitaper, and no padding. Each is an option on both
  sides.
- **Served spectrum**: the station holds the spectrum at even 0.1 Hz steps
  (or the resolution, when that is coarser), using the bucket centres.
  FlightForge serves every bin.
- **Peak finding**: here the peak height is the parabola through the log
  amplitude (the same vertex as FlightForge's quadratic on log power).
  FlightForge's Jain interpolation for the rectangular window is not
  ported.
- **Confidence bands**: one ν for every bin (see Estimates).
- **Notch Q**: here it is `f / max(2·excess width, 4·effective
  resolution)`, from 2 to 50. FlightForge's older `filter.rs` uses
  `f / max(2·width, 4·resolution)`, from 2 to 20.
- **Recommended filter**: notches here are only for likely stand
  resonances: narrow peaks, or peaks also present before ignition. The
  older `filter.rs` notches every narrow, prominent peak above twice the
  bandwidth, up to 4 of them, and makes its ripple test only when there are
  no notches.
- **Mode names**: `off`, `auto`, `manual` here, as FlightForge; the UI calls
  `auto` "Recommended".
