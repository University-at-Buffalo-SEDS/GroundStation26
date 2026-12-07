//! The DAQ DAC waveform specification (DAQ-Board docs/dac-waveforms.md), bit
//! for bit: table generation, volts-to-code, CRC-32 and timer/table-length
//! selection. The GS previews exactly what the DAQ will play, reports the
//! achieved frequency before sending, and checks the table CRC the DAQ
//! reports. Keep every expression in the order the spec writes it: the
//! tables are only identical because both sides round the same operations.
use super::model::{
    BUFFER_GAIN, CONNECTOR_MAX_V, CONNECTOR_MIN_V, DAC_LIMIT_TOLERANCE_V, DAC_MAX_V, DAC_MIN_V,
};
use super::wire::{ChannelStatus, Command, FLAG_RAMP_DOWN, Waveform};
use serde::Serialize;

pub const CLOCK_HZ: u32 = 160_000_000;
pub const UPDATE_MAX_HZ: f64 = 200_000.0;
pub const UPDATE_MIN_HZ: f64 = 0.05;
pub const PERIODIC_LEN_MIN: u16 = 16;
pub const PERIODIC_LEN_MAX: u16 = 256;
pub const NOISE_LEN: u16 = 256;
pub const NOISE_SEED: u32 = 0x2545_F491;
pub const ARB_LEN_MIN: u16 = 16;
pub const ARB_LEN_MAX: u16 = 512;
pub const SHAPE_MAX: i16 = 32767;
pub const FREQ_MIN_HZ: f64 = 0.01;
pub const FREQ_MAX_HZ: f64 = 10_000.0;
pub const NOISE_RATE_MIN_HZ: f64 = 1.0;
pub const SWEEP_MIN_MS: u32 = 100;
pub const SWEEP_MAX_MS: u32 = 600_000;
pub const STEPS_MIN: u16 = 2;
pub const STEPS_MAX: u16 = 256;
pub const DWELL_MIN_MS: u32 = 10;
pub const DWELL_MAX_MS: u32 = 20_000;
pub const DUTY_MIN_Q16: u16 = 656;
pub const DUTY_MAX_Q16: u16 = 64_880;
/// The only codes the DAC plays at the default gain 1 (unreworked hardware):
/// the smallest code at or above the pin minimum, ceil(0.10 * 4095 / 3.3) =
/// 125, and the largest at or below the pin maximum, floor(2.00 * 4095 / 3.3)
/// = 2481 (the DAQ's DAQ_DAC_CODE_LO/HI; a test checks the derivation from
/// the gain).
pub const CODE_LO: u16 = 125;
pub const CODE_HI: u16 = 2481;
pub const FREQ_TOLERANCE: f64 = 1e-5;
const SPLIT_TRIES: f64 = 64.0;
const CHOOSE_SPLIT_TRIES: f64 = 3.0;
const VREF_V: f64 = 3.3;

const HALF_PI: f64 = 1.5707963267948966;
const C3: f64 = -1.0 / 6.0;
const C5: f64 = 1.0 / 120.0;
const C7: f64 = -1.0 / 5040.0;
const C9: f64 = 1.0 / 362880.0;
const C11: f64 = -1.0 / 39916800.0;
const C13: f64 = 1.0 / 6227020800.0;
const C15: f64 = -1.0 / 1307674368000.0;

/// sin(2 pi x) from basic double arithmetic only (spec "Determinism").
pub fn sin_turns(x: f64) -> f64 {
    let x = x - x.floor();
    let y = 4.0 * x;
    let q = y.floor();
    let mut r = y - q;
    let quadrant = (q as i64) & 3;
    if quadrant & 1 == 1 {
        r = 1.0 - r;
    }
    let t = r * HALF_PI;
    let t2 = t * t;
    let mut s = C15;
    s = C13 + t2 * s;
    s = C11 + t2 * s;
    s = C9 + t2 * s;
    s = C7 + t2 * s;
    s = C5 + t2 * s;
    s = C3 + t2 * s;
    s = 1.0 + t2 * s;
    s *= t;
    if quadrant >= 2 { -s } else { s }
}

pub fn unit(waveform: Waveform, flags: u8, duty_q16: u16, x: f64) -> f64 {
    match waveform {
        Waveform::Sine | Waveform::Chirp => sin_turns(x),
        Waveform::Square => {
            if x < f64::from(duty_q16) / 65536.0 {
                1.0
            } else {
                -1.0
            }
        }
        Waveform::Triangle => {
            if x < 0.5 {
                -1.0 + 4.0 * x
            } else {
                3.0 - 4.0 * x
            }
        }
        Waveform::Sawtooth => {
            if flags & FLAG_RAMP_DOWN != 0 {
                1.0 - 2.0 * x
            } else {
                -1.0 + 2.0 * x
            }
        }
        _ => 0.0,
    }
}

/// floor(v * 4095 / 3.3 + 0.5) saturated to CODE_LO..CODE_HI (NaN gives
/// CODE_LO): no table holds a code outside the output limit.
pub fn volts_to_code(volts: f64) -> u16 {
    if !(volts > 0.0) {
        return CODE_LO;
    }
    let code = (volts * 4095.0 / VREF_V + 0.5).floor();
    if code <= f64::from(CODE_LO) {
        CODE_LO
    } else if code >= f64::from(CODE_HI) {
        CODE_HI
    } else {
        code as u16
    }
}

pub fn code_to_volts(code: u16) -> f64 {
    f64::from(code.min(4095)) * VREF_V / 4095.0
}

/// Table-generation inputs, exactly as the DAQ applied them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Params {
    pub waveform: Waveform,
    pub flags: u8,
    pub steps: u16,
    pub phase_q16: u16,
    pub duty_q16: u16,
    pub amplitude_v: f32,
    pub offset_v: f32,
}
impl Params {
    pub fn from_command(c: &Command) -> Self {
        Self {
            waveform: c.waveform,
            flags: c.flags,
            steps: c.steps,
            phase_q16: c.phase_q16,
            duty_q16: c.duty_q16,
            amplitude_v: c.amplitude_v,
            offset_v: c.offset_v,
        }
    }
    pub fn from_status(c: &ChannelStatus) -> Option<Self> {
        Some(Self {
            waveform: Waveform::from_u8(c.waveform)?,
            flags: c.flags,
            steps: c.steps,
            phase_q16: c.phase_q16,
            duty_q16: c.duty_q16,
            amplitude_v: c.amplitude_v,
            offset_v: c.offset_v,
        })
    }
}

/// The n codes of a built-in waveform; None for arbitrary or a bad length.
pub fn fill(p: &Params, n: u16) -> Option<Vec<u16>> {
    if n == 0 {
        return None;
    }
    let a = f64::from(p.amplitude_v);
    let o = f64::from(p.offset_v);
    let n_f = f64::from(n);
    Some(match p.waveform {
        Waveform::Dc => vec![volts_to_code(o); usize::from(n)],
        Waveform::Staircase => {
            if n < 2 {
                return None;
            }
            (0..n)
                .map(|i| volts_to_code(o - a + 2.0 * a * f64::from(i) / f64::from(n - 1)))
                .collect()
        }
        Waveform::Noise => {
            let mut s = NOISE_SEED;
            (0..n)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    let u = f64::from(s >> 8) / 8388608.0 - 1.0;
                    volts_to_code(o + a * u)
                })
                .collect()
        }
        Waveform::Arbitrary => return None,
        w => {
            let phase = f64::from(p.phase_q16) / 65536.0;
            (0..n)
                .map(|i| {
                    let mut x = f64::from(i) / n_f + phase;
                    x -= x.floor();
                    volts_to_code(o + a * unit(w, p.flags, p.duty_q16, x))
                })
                .collect()
        }
    })
}

/// Codes for an uploaded normalized shape (Q15), scaled like a built-in wave:
/// `o + a * (s[j] / 32767)`, `j = (i + rot) mod n`,
/// `rot = ((phase_q16 * n + 32768) >> 16) mod n`.
pub fn fill_shape(p: &Params, shape: &[i16]) -> Option<Vec<u16>> {
    let n = u32::try_from(shape.len()).ok().filter(|n| *n > 0)?;
    let a = f64::from(p.amplitude_v);
    let o = f64::from(p.offset_v);
    let rot = ((u32::from(p.phase_q16) * n + 32768) >> 16) % n;
    Some(
        (0..n)
            .map(|i| {
                let u = f64::from(shape[((i + rot) % n) as usize]) / 32767.0;
                volts_to_code(o + a * u)
            })
            .collect(),
    )
}

/// The CRC that identifies an uploaded shape (its int16 samples, LE).
pub fn shape_crc(shape: &[i16]) -> u32 {
    crc32(&shape.iter().map(|s| *s as u16).collect::<Vec<_>>())
}

/// CRC-32/ISO-HDLC of the codes as little-endian u16 bytes.
pub fn crc32(codes: &[u16]) -> u32 {
    let mut crc = !0u32;
    for code in codes {
        for byte in code.to_le_bytes() {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
    }
    !crc
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Split {
    pub psc: u16,
    pub arr: u16,
    pub update_hz: f64,
}

fn split_tries(clock_hz: u32, rate_hz: f64, tries: f64) -> Option<Split> {
    if clock_hz == 0 || !(UPDATE_MIN_HZ..=UPDATE_MAX_HZ).contains(&rate_hz) {
        return None;
    }
    let clock = f64::from(clock_hz);
    let total = clock / rate_hz;
    if !(total >= 2.0) {
        return None;
    }
    let first = ((total - 1.0) / 65536.0).floor();
    let mut best: Option<(Split, f64)> = None;
    let mut p = first;
    while p < first + tries && p <= 65535.0 {
        let div = p + 1.0;
        let a = (total / div + 0.5).floor().clamp(2.0, 65536.0);
        let achieved = clock / (div * a);
        let err = (achieved - rate_hz).abs();
        if best.is_none_or(|(_, e)| err < e) {
            best = Some((
                Split {
                    psc: p as u16,
                    arr: (a - 1.0) as u16,
                    update_hz: achieved,
                },
                err,
            ));
        }
        p += 1.0;
    }
    best.map(|(s, _)| s)
}

/// A lone timer split (staircase, noise, chirp, uploaded table).
pub fn split(clock_hz: u32, rate_hz: f64) -> Option<Split> {
    split_tries(clock_hz, rate_hz, SPLIT_TRIES)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Rate {
    pub samples: u16,
    pub psc: u16,
    pub arr: u16,
    pub update_hz: f64,
    pub frequency_hz: f64,
}

/// Longest even table length within 10 ppm, else least error.
pub fn choose(clock_hz: u32, frequency_hz: f64, n_min: u16, n_max: u16) -> Option<Rate> {
    if !(frequency_hz > 0.0) || n_min < 2 || n_max < n_min {
        return None;
    }
    let mut best: Option<(Rate, f64)> = None;
    let mut n = n_max & !1;
    while n >= n_min && n >= 2 {
        let rate = frequency_hz * f64::from(n);
        if (UPDATE_MIN_HZ..=UPDATE_MAX_HZ).contains(&rate)
            && let Some(s) = split_tries(clock_hz, rate, CHOOSE_SPLIT_TRIES)
        {
            let f = s.update_hz / f64::from(n);
            let err = (f - frequency_hz).abs();
            if best.is_none_or(|(_, e)| err < e) {
                best = Some((
                    Rate {
                        samples: n,
                        psc: s.psc,
                        arr: s.arr,
                        update_hz: s.update_hz,
                        frequency_hz: f,
                    },
                    err,
                ));
            }
            if err <= frequency_hz * FREQ_TOLERANCE {
                break;
            }
        }
        n -= 2;
    }
    best.map(|(r, _)| r)
}

pub fn chirp_len(start_hz: f64, stop_hz: f64) -> u16 {
    let top = start_hz.max(stop_hz);
    if !(top > 0.0) {
        return PERIODIC_LEN_MIN;
    }
    let fit = (UPDATE_MAX_HZ / top).floor();
    let n = if fit >= f64::from(PERIODIC_LEN_MAX) {
        u32::from(PERIODIC_LEN_MAX)
    } else {
        fit as u32
    } & !1;
    n.max(u32::from(PERIODIC_LEN_MIN)) as u16
}

/// Instantaneous chirp frequency `elapsed_ms` into a repeating sweep (the
/// DAQ retunes to this every 50 ms; status reports the live value).
#[cfg(test)]
pub fn chirp_hz(start_hz: f64, stop_hz: f64, sweep_ms: u32, log: bool, elapsed_ms: u64) -> f64 {
    if sweep_ms == 0 {
        return start_hz;
    }
    let frac = (elapsed_ms % u64::from(sweep_ms)) as f64 / f64::from(sweep_ms);
    if log && start_hz > 0.0 && stop_hz > 0.0 {
        start_hz * (stop_hz / start_hz).powf(frac)
    } else {
        start_hz + (stop_hz - start_hz) * frac
    }
}

/// What the DAQ will play for a command: the table, its CRC and the timing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Plan {
    pub samples: u16,
    pub psc: u16,
    pub arr: u16,
    pub update_hz: f64,
    /// Period rate; noise: sample rate; 0 for DC and staircase.
    pub frequency_hz: f64,
    /// Staircase only.
    pub dwell_ms: u32,
    pub table_crc: u32,
    #[serde(skip)]
    pub table: Vec<u16>,
}

/// The DAQ's `daq_dac_plan` for an already-clamped command. An arbitrary
/// command carries no table here (pass the uploaded codes to `plan_table`).
pub fn plan(command: &Command) -> Option<Plan> {
    let w = command.waveform;
    let params = Params::from_command(command);
    let f = f64::from(command.frequency_hz);
    let (n, timing) = match w {
        Waveform::Dc => (1, None),
        Waveform::Staircase => {
            if !(STEPS_MIN..=STEPS_MAX).contains(&command.steps) || command.dwell_ms == 0 {
                return None;
            }
            let s = split(CLOCK_HZ, 1000.0 / f64::from(command.dwell_ms))?;
            (command.steps, Some(s))
        }
        Waveform::Noise => (NOISE_LEN, Some(split(CLOCK_HZ, f)?)),
        Waveform::Chirp => {
            let n = chirp_len(f, f64::from(command.frequency_stop_hz));
            (n, Some(split(CLOCK_HZ, f * f64::from(n))?))
        }
        Waveform::Arbitrary => return None,
        _ => {
            let r = choose(CLOCK_HZ, f, PERIODIC_LEN_MIN, PERIODIC_LEN_MAX)?;
            (
                r.samples,
                Some(Split {
                    psc: r.psc,
                    arr: r.arr,
                    update_hz: r.update_hz,
                }),
            )
        }
    };
    let table = fill(&params, n)?;
    Some(finish(w, n, timing, crc32(&table), table))
}

/// What the DAQ plays for an (already clamped) arbitrary command whose
/// uploaded shape is `shape`.
pub fn plan_shape(command: &Command, shape: &[i16]) -> Option<Plan> {
    let n = u16::try_from(shape.len()).ok()?;
    if !(ARB_LEN_MIN..=ARB_LEN_MAX).contains(&n) || n % 2 != 0 {
        return None;
    }
    let s = split(CLOCK_HZ, f64::from(command.frequency_hz) * f64::from(n))?;
    let table = fill_shape(&Params::from_command(command), shape)?;
    Some(finish(
        Waveform::Arbitrary,
        n,
        Some(s),
        crc32(&table),
        table,
    ))
}

fn finish(w: Waveform, n: u16, timing: Option<Split>, crc: u32, table: Vec<u16>) -> Plan {
    let mut plan = Plan {
        samples: n,
        psc: 0,
        arr: 0,
        update_hz: 0.0,
        frequency_hz: 0.0,
        dwell_ms: 0,
        table_crc: crc,
        table,
    };
    if let Some(s) = timing {
        plan.psc = s.psc;
        plan.arr = s.arr;
        // The DAQ reports these as f32.
        plan.update_hz = f64::from(s.update_hz as f32);
        match w {
            Waveform::Staircase => plan.dwell_ms = (1000.0 / s.update_hz + 0.5) as u32,
            Waveform::Noise => plan.frequency_hz = f64::from(s.update_hz as f32),
            _ => plan.frequency_hz = f64::from((s.update_hz / f64::from(n)) as f32),
        }
    }
    plan
}

/// The CRC a channel's status should report for its applied parameters, or
/// None when it cannot be predicted (arbitrary: compare with the upload).
pub fn expected_status_crc(ch: &ChannelStatus) -> Option<u32> {
    let p = Params::from_status(ch)?;
    if p.waveform == Waveform::Arbitrary || ch.samples == 0 {
        return None;
    }
    fill(&p, ch.samples).map(|t| crc32(&t))
}

/// The DAQ's request check: offset (DC) or offset +/- amplitude (every
/// other waveform) within the connector limit, on the float32 pin values it
/// receives widened to double and scaled by the gain (exact at 2). The DAQ
/// refuses anything else (OUT_OF_RANGE).
pub fn request_in_range(offset_v: f32, amplitude_v: f32, has_amplitude: bool) -> bool {
    let o = f64::from(offset_v) * BUFFER_GAIN;
    let a = f64::from(amplitude_v) * BUFFER_GAIN;
    let lo = CONNECTOR_MIN_V - DAC_LIMIT_TOLERANCE_V;
    let hi = CONNECTOR_MAX_V + DAC_LIMIT_TOLERANCE_V;
    if !has_amplitude {
        return lo <= o && o <= hi;
    }
    a >= 0.0 && o - a >= lo && o + a <= hi
}

/// The DAQ's float clamp of amplitude/offset (a second layer behind the
/// request check), so a command the GS sends is already exactly what the
/// DAQ applies (no 1-ulp re-clamp on the DAQ).
pub fn clamp_pin(offset_v: f32, amplitude_v: f32, has_amplitude: bool) -> (f32, f32) {
    let lo = DAC_MIN_V as f32;
    let hi = DAC_MAX_V as f32;
    let o = offset_v.clamp(lo, hi);
    if !has_amplitude {
        return (o, 0.0);
    }
    let headroom = (o - lo).min(hi - o);
    (o, amplitude_v.clamp(0.0, headroom))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(w: Waveform, amp: f32, off: f32, f: f32) -> Command {
        Command {
            waveform: w,
            amplitude_v: amp,
            offset_v: off,
            frequency_hz: f,
            duty_q16: 32768,
            enable: true,
            lease_ms: 3000,
            sequence: 1,
            ..Command::default()
        }
    }

    /// DAQ-Board tests/test_dac_waveforms.py GOLDEN, computed by the firmware C
    /// (request clamped by daq_dac_clamp, as the GS does with clamp_pin). Pin
    /// volts: the full-range 1.05 +/- 0.95 V requests (the same at the
    /// connector at the default gain 1) reach both saturated codes.
    #[test]
    fn golden_vectors_match_the_firmware() {
        #[rustfmt::skip]
        let golden: [(&str, Waveform, u8, f32, f32, f32, u16, u16, u16, u32, f32, u32, u16, u16, u16, u32); 10] = [
            ("sine10", Waveform::Sine, 0, 0.95, 1.05, 10.0, 0, 32768, 0, 0, 0.0, 0, 256, 0, 62499, 0xE78D_1CA2),
            ("sine123p90", Waveform::Sine, 0, 0.95, 1.05, 123.4, 16384, 32768, 0, 0, 0.0, 0, 236, 0, 5493, 0xA0BC_4852),
            ("square50d25", Waveform::Square, 0, 0.95, 1.05, 50.0, 0, 16384, 0, 0, 0.0, 0, 256, 0, 12499, 0xEA59_EBFD),
            ("tri1", Waveform::Triangle, 0, 0.95, 1.05, 1.0, 0, 32768, 0, 0, 0.0, 0, 256, 9, 62499, 0xBCF4_F94F),
            ("saw7777", Waveform::Sawtooth, 0, 0.95, 1.05, 7777.0, 0, 32768, 0, 0, 0.0, 0, 18, 0, 1142, 0x587B_142D),
            ("sawdown2p5", Waveform::Sawtooth, 1, 0.95, 1.05, 2.5, 0, 32768, 0, 0, 0.0, 0, 256, 3, 62499, 0x62B6_ECBB),
            ("stair11", Waveform::Staircase, 0, 0.95, 1.05, 0.0, 0, 32768, 11, 500, 0.0, 0, 11, 1249, 63999, 0x0FEA_7B9F),
            ("noise1k", Waveform::Noise, 0, 0.5, 1.05, 1000.0, 0, 32768, 0, 0, 0.0, 0, 256, 3, 39999, 0x719B_BB61),
            ("chirp10to1k", Waveform::Chirp, 0, 0.95, 1.05, 10.0, 0, 32768, 0, 0, 1000.0, 10000, 200, 1, 39999, 0xB4D2_8B86),
            ("dc1p25", Waveform::Dc, 0, 0.0, 1.25, 0.0, 0, 32768, 0, 0, 0.0, 0, 1, 0, 0, 0x2F22_AB05),
        ];
        for (
            name,
            w,
            flags,
            amp,
            off,
            f,
            phase,
            duty,
            steps,
            dwell,
            fstop,
            sweep,
            n,
            psc,
            arr,
            crc,
        ) in golden
        {
            assert!(request_in_range(off, amp, w != Waveform::Dc), "{name}");
            let (off, amp) = clamp_pin(off, amp, w != Waveform::Dc);
            let mut c = command(w, amp, off, f);
            c.flags = flags;
            c.phase_q16 = phase;
            c.duty_q16 = duty;
            c.steps = steps;
            c.dwell_ms = dwell;
            c.frequency_stop_hz = fstop;
            c.sweep_ms = sweep;
            let p = plan(&c).unwrap();
            assert_eq!(
                (p.samples, p.psc, p.arr, p.table_crc),
                (n, psc, arr, crc),
                "{name}"
            );
            assert!(
                p.table.iter().all(|c| (CODE_LO..=CODE_HI).contains(c)),
                "{name}"
            );
        }
    }

    /// DAQ-Board test_golden_shape_vector.
    #[test]
    fn golden_shape_vector_matches_the_firmware() {
        let shape: Vec<i16> = (0..64)
            .map(|i| {
                let x = f64::from(i) / 64.0;
                let y = if x < 0.5 {
                    -1.0 + 4.0 * x
                } else {
                    3.0 - 4.0 * x
                };
                (32767.0 * y + 0.5).floor() as i16
            })
            .collect();
        assert_eq!(shape_crc(&shape), 0x7911_9F9E);
        let (off, amp) = clamp_pin(1.05, 0.95, true);
        let mut c = command(Waveform::Arbitrary, amp, off, 100.0);
        c.phase_q16 = 16384;
        let p = plan_shape(&c, &shape).unwrap();
        assert_eq!(
            (p.samples, p.psc, p.arr, p.table_crc),
            (64, 0, 24999, 0xF66F_A212)
        );
        assert_eq!(
            (p.table.iter().min(), p.table.iter().max()),
            (Some(&CODE_LO), Some(&CODE_HI))
        );
        // Same shape at another frequency and amplitude: retimed and rescaled.
        let mut c2 = c;
        c2.frequency_hz = 1000.0;
        c2.amplitude_v = 0.25;
        c2.offset_v = 0.5;
        c2.phase_q16 = 0;
        let q = plan_shape(&c2, &shape).unwrap();
        assert_eq!((q.frequency_hz, q.update_hz), (1000.0, 64_000.0));
        for (i, code) in q.table.iter().enumerate() {
            assert_eq!(
                *code,
                volts_to_code(0.5 + 0.25 * (f64::from(shape[i]) / 32767.0))
            );
        }
        // Quarter-turn phase rotates by n/4.
        c2.phase_q16 = 16384;
        let r = plan_shape(&c2, &shape).unwrap();
        assert!((0..64).all(|i| r.table[i] == q.table[(i + 16) % 64]));
    }

    #[test]
    fn sine_and_codes() {
        for i in -2000..=2000 {
            let x = f64::from(i) / 791.9;
            assert!((sin_turns(x) - (std::f64::consts::TAU * x).sin()).abs() < 1e-11);
        }
        // The limit codes at the default gain 1 (unreworked hardware): the
        // connector window 0.10-2.00 V is the pin window too,
        // ceil(0.10 * 4095 / 3.3) and floor(2.00 * 4095 / 3.3).
        assert_eq!(BUFFER_GAIN, 1.0);
        assert_eq!((CONNECTOR_MIN_V, CONNECTOR_MAX_V), (0.10, 2.00));
        assert_eq!((DAC_MIN_V, DAC_MAX_V), (0.10, 2.00));
        assert_eq!((CODE_LO, CODE_HI), (125, 2481));
        assert_eq!(f64::from(CODE_LO), (DAC_MIN_V * 4095.0 / VREF_V).ceil());
        assert_eq!(f64::from(CODE_HI), (DAC_MAX_V * 4095.0 / VREF_V).floor());
        assert!(code_to_volts(CODE_LO) >= DAC_MIN_V && code_to_volts(CODE_LO - 1) < DAC_MIN_V);
        assert!(code_to_volts(CODE_HI) <= DAC_MAX_V && code_to_volts(CODE_HI + 1) > DAC_MAX_V);
        // Saturation at both ends (0.10 V rounds to 124 and 2.00 V to 2482).
        assert_eq!(volts_to_code(0.10), CODE_LO);
        assert_eq!(volts_to_code(f64::from(0.10f32)), CODE_LO);
        assert_eq!(volts_to_code(2.0), CODE_HI);
        assert_eq!(volts_to_code(0.102), 127);
        assert_eq!(volts_to_code(1.998), 2479);
        assert_eq!(
            (
                volts_to_code(-1.0),
                volts_to_code(0.0),
                volts_to_code(f64::NAN),
                volts_to_code(f64::NEG_INFINITY),
                volts_to_code(9.0),
                volts_to_code(f64::INFINITY)
            ),
            (CODE_LO, CODE_LO, CODE_LO, CODE_LO, CODE_HI, CODE_HI)
        );
        assert_eq!(volts_to_code(2.5), CODE_HI);
        assert_eq!(volts_to_code(0.825), 1024);
        assert_eq!(volts_to_code(f64::from(0.825f32)), 1024);
        // The firmware's CRC check value.
        let bytes: Vec<u16> = vec![
            u16::from_le_bytes([b'1', b'2']),
            u16::from_le_bytes([b'3', b'4']),
        ];
        assert_eq!(crc32(&bytes), 0x9BE3_E0A3);
    }

    #[test]
    fn rates_stay_within_limits_and_report_achieved_frequency() {
        let mut f = 0.01;
        let mut worst: f64 = 0.0;
        while f <= 10_000.0 {
            let r = choose(CLOCK_HZ, f, 16, 256).unwrap();
            assert!(r.samples % 2 == 0 && (16..=256).contains(&r.samples));
            assert!(r.update_hz <= UPDATE_MAX_HZ);
            let e = (r.frequency_hz - f).abs() / f;
            if f <= 500.0 {
                assert!(e <= 1e-5, "{f}");
            }
            worst = worst.max(e);
            f *= 1.0137;
        }
        assert!(worst < 5e-4);
        assert!(choose(CLOCK_HZ, 20_000.0, 16, 256).is_none());
        assert_eq!(chirp_len(10.0, 1000.0), 200);
        assert_eq!(chirp_len(10_000.0, 1.0), 20);
        assert!((chirp_hz(10.0, 1000.0, 10_000, true, 5000) - 100.0).abs() < 1e-9);
        assert_eq!(chirp_hz(100.0, 1100.0, 10_000, false, 15_000), 600.0);
        let mut c = command(Waveform::Arbitrary, 1.0, 1.6, 390.625);
        let p = plan_shape(&c, &[0; 512]).unwrap();
        assert_eq!((p.update_hz, p.frequency_hz), (200_000.0, 390.625));
        c.frequency_hz = 391.0;
        assert!(plan_shape(&c, &[0; 512]).is_none());
        assert!(plan_shape(&c, &[0; 15]).is_none());
        assert!(plan_shape(&c, &[0; 514]).is_none());
    }

    #[test]
    fn status_crc_prediction() {
        let c = command(Waveform::Square, 0.2, 0.8, 50.0);
        let p = plan(&c).unwrap();
        let ch = ChannelStatus {
            active: true,
            waveform: Waveform::Square as u8,
            amplitude_v: 0.2,
            offset_v: 0.8,
            duty_q16: 32768,
            samples: p.samples,
            table_crc: p.table_crc,
            ..ChannelStatus::default()
        };
        assert_eq!(expected_status_crc(&ch), Some(p.table_crc));
        let off_by_ulp = ChannelStatus {
            amplitude_v: f32::from_bits(0.2f32.to_bits() - 1),
            ..ch
        };
        // A different applied amplitude still predicts a self-consistent CRC.
        assert!(expected_status_crc(&off_by_ulp).is_some());
        assert_eq!(clamp_pin(1.75, 0.5, true), (1.75, (2.00f64 as f32) - 1.75));
        assert_eq!(clamp_pin(9.0, 1.0, false), (2.0, 0.0));
    }

    #[test]
    fn request_range_is_refused_not_clamped() {
        // Requests in connector volts, sent as pin volts (/ gain, exact).
        let g = BUFFER_GAIN as f32;
        let r = |o: f32, a: f32, h: bool| request_in_range(o / g, a / g, h);
        // DC: offset only, amplitude ignored; 0.10 and 2.00 V at P10 accepted.
        assert!(r(0.1, 0.0, false) && r(2.0, 0.0, false));
        assert!(r(1.0, 5.0, false));
        assert!(!r(0.0999, 0.0, false));
        assert!(!r(2.0001, 0.0, false));
        assert!(!r(f32::NAN, 0.0, false));
        // Every other waveform: offset +/- amplitude inside the limit.
        assert!(r(1.05, 0.95, true));
        assert!(r(1.9, 0.1, true));
        assert!(r(0.1, 0.0, true) && r(2.0, 0.0, true));
        assert!(!r(1.05, 0.9501, true));
        assert!(!r(1.5, 0.6, true));
        assert!(!r(0.5, 0.4001, true));
        assert!(!r(1.0, -0.1, true));
        assert!(!r(0.0999, 0.0, true));
        assert!(!r(2.0001, 0.0, true));
        assert!(!r(f32::INFINITY, 0.0, true));
        // Raw pin volts: at gain 1 the pin window is the connector window.
        assert!(request_in_range(0.10, 0.0, false) && request_in_range(2.0, 0.0, false));
        assert!(!request_in_range(0.0999, 0.0, false) && !request_in_range(2.0001, 0.0, false));
        assert!(!request_in_range(0.05, 0.0, false) && !request_in_range(4.0, 0.0, false));
    }
}
