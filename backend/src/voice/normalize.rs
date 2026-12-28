//! Stream voice levelling: a per-speaker loudness normaliser for the
//! stream's (programme) audio only (docs/backend/crew-voice.md, "Stream
//! voice levelling").
//!
//! Every source that enters the stream's audio history (each crew member,
//! the RRLS radio and each commentary microphone) is its own speaker with
//! its own state. Per 20 ms frame:
//!
//! 1. Level: the frame's RMS. Frames below the absolute gate (-50 dBFS) or
//!    more than 15 dB under the speaker's level are pauses or noise and do
//!    not move the level; louder frames move it with a 0.4 s attack and a
//!    3 s release (short-term RMS, LUFS-like gating).
//! 2. Gain: target / level, held within ±18 dB. 250 ms after the last frame
//!    above the gate the gain is at most 1 (never a boost), so silence and
//!    room noise are not pumped up between phrases; a speaker's first
//!    frames use unity gain until it has spoken.
//! 3. Limiter: the frame's peak may not pass the speaker's share of the
//!    mix ceiling (-1 dBFS split over the speakers heard in the last
//!    second, at most half of it for one speaker), with an instant attack
//!    and a 150 ms release, and every sample is clamped to that share. The
//!    stream page adds the speakers' frames together, so the shares keep
//!    their sum within full scale.
//!
//! The gain moves in a straight line across each frame (no steps). State is
//! a fixed array of `MAX_SPEAKERS` slots, no heap: a speaker's slot is freed
//! when it leaves (`forget`), after `IDLE` without frames, or, when every
//! slot is taken, the longest-silent speaker's slot is reused. Nothing here
//! allocates.
use std::time::{Duration, Instant};

/// Samples per 20 ms frame (16 kHz mono PCM16).
const SAMPLES: usize = super::FRAME_SAMPLES;
const FULL_SCALE: f32 = 32_768.0;
/// The mix's peak ceiling, -1 dBFS.
const CEILING: f32 = 0.891_250_9 * FULL_SCALE;
/// One speaker alone keeps half the ceiling, so a second voice fits.
const MIN_SHARES: usize = 2;
/// Frames under this RMS (-50 dBFS) are silence or noise.
const ABSOLUTE_GATE: f32 = 0.003_162_278 * FULL_SCALE;
/// Frames this far under the speaker's level do not move it (15 dB).
const RELATIVE_GATE: f32 = 0.177_827_9;
/// Gain limits, ±18 dB.
pub(super) const MAX_GAIN: f32 = 7.943_282;
const MIN_GAIN: f32 = 1.0 / MAX_GAIN;
/// Level smoothing per frame: 0.4 s attack, 3 s release (1 - e^(-20ms/τ)).
const LEVEL_ATTACK: f32 = 0.048_770_6;
const LEVEL_RELEASE: f32 = 0.006_644_5;
/// Limiter release per frame (150 ms).
const LIMITER_RELEASE: f32 = 0.124_826_7;
/// After the last voiced frame the gain is held this long (pauses between
/// syllables and words), then never above 1 until the speaker talks again.
const HOLD: Duration = Duration::from_millis(250);
/// Speakers heard within this window share the ceiling.
const ACTIVE: Duration = Duration::from_secs(1);
/// A speaker's state is dropped after this long without a frame.
pub(super) const IDLE: Duration = Duration::from_secs(30);
/// Slots: 32 crew participants, 4 commentary microphones, the radio and
/// spares for a leave that has not been seen yet.
pub(super) const MAX_SPEAKERS: usize = 48;

/// Levelling on or off and its target, from the station parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Settings {
    pub enabled: bool,
    /// Target RMS, dBFS.
    pub target_dbfs: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            target_dbfs: -20.0,
        }
    }
}

impl Settings {
    /// The station's current values; read per frame without allocating.
    pub(super) fn current() -> Self {
        use crate::station_parameters as p;
        let enabled = p::value(p::STREAM_VOICE_LEVELLING);
        let target = p::value(p::STREAM_VOICE_LEVEL_DBFS);
        let default = Self::default();
        Self {
            enabled: if enabled.is_finite() {
                enabled >= 0.5
            } else {
                default.enabled
            },
            target_dbfs: if target.is_finite() {
                target.clamp(-30.0, -12.0) as f32
            } else {
                default.target_dbfs
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    speaker: u32,
    last_frame: Instant,
    /// Last frame above the gate (the ceiling's share counts it).
    last_voiced: Option<Instant>,
    /// Smoothed mean square of voiced frames; 0 until it has spoken.
    level: f32,
    /// Gain at the end of the last frame (the next frame starts from it).
    gain: f32,
    /// Limiter gain, ≤ 1.
    limiter: f32,
}

/// The per-speaker states of the stream's audio.
pub(super) struct Normalizer {
    slots: [Option<Slot>; MAX_SPEAKERS],
}

impl Default for Normalizer {
    fn default() -> Self {
        Self {
            slots: [None; MAX_SPEAKERS],
        }
    }
}

#[inline]
fn sample(pcm: &[u8], i: usize) -> f32 {
    f32::from(i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]]))
}

impl Normalizer {
    /// Levels one frame of `speaker` in place (PCM16 little endian, 320
    /// samples). Off: the frame is left as sent and every state dropped.
    pub(super) fn process(
        &mut self,
        speaker: u32,
        pcm: &mut [u8],
        now: Instant,
        settings: Settings,
    ) {
        if !settings.enabled {
            self.slots = [None; MAX_SPEAKERS];
            return;
        }
        if pcm.len() != SAMPLES * 2 {
            return;
        }
        // Analysis: RMS and peak of the frame as sent.
        let (mut energy, mut peak) = (0.0f32, 0.0f32);
        for i in 0..SAMPLES {
            let x = sample(pcm, i);
            energy += x * x;
            peak = peak.max(x.abs());
        }
        let mean_square = energy / SAMPLES as f32;
        let voiced = mean_square >= ABSOLUTE_GATE * ABSOLUTE_GATE;

        // The slot, and how many speakers share the ceiling.
        let index = self.slot(speaker, now);
        let mut active = 1usize;
        for (k, other) in self.slots.iter().enumerate() {
            if k != index
                && other
                    .and_then(|s| s.last_voiced)
                    .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE)
            {
                active += 1;
            }
        }
        let Some(slot) = self.slots[index].as_mut() else {
            return;
        };
        slot.last_frame = now;
        if voiced {
            slot.last_voiced = Some(now);
            if slot.level <= 0.0 {
                slot.level = mean_square;
            } else if mean_square >= slot.level * RELATIVE_GATE * RELATIVE_GATE {
                let rate = if mean_square > slot.level {
                    LEVEL_ATTACK
                } else {
                    LEVEL_RELEASE
                };
                slot.level += (mean_square - slot.level) * rate;
            }
        }

        // Gain: the target over the level, never a boost below the gate.
        let target = FULL_SCALE * 10f32.powf(settings.target_dbfs / 20.0);
        let mut gain = if slot.level > 0.0 {
            (target / slot.level.sqrt()).clamp(MIN_GAIN, MAX_GAIN)
        } else {
            1.0
        };
        let held = slot
            .last_voiced
            .is_some_and(|t| now.saturating_duration_since(t) < HOLD);
        if !held {
            gain = gain.min(1.0);
        }

        // Limiter: this speaker's share of the ceiling.
        let share = CEILING / active.max(MIN_SHARES) as f32;
        let needed = if peak * gain > share {
            share / (peak * gain)
        } else {
            1.0
        };
        slot.limiter = if needed < slot.limiter {
            needed
        } else {
            (slot.limiter + (1.0 - slot.limiter) * LIMITER_RELEASE).min(needed)
        };
        let end = gain * slot.limiter;
        let start = slot.gain;
        slot.gain = end;

        // Apply: a straight line from the last frame's gain, every sample
        // within the share.
        let step = (end - start) / SAMPLES as f32;
        for i in 0..SAMPLES {
            let g = start + step * (i + 1) as f32;
            let y = (sample(pcm, i) * g).clamp(-share, share);
            let out = y.round() as i16;
            pcm[2 * i..2 * i + 2].copy_from_slice(&out.to_le_bytes());
        }
    }

    /// The speaker left: its state is dropped at once.
    pub(super) fn forget(&mut self, speaker: u32) {
        for slot in &mut self.slots {
            if slot.is_some_and(|s| s.speaker == speaker) {
                *slot = None;
            }
        }
    }

    /// Speakers with a state (tests and the documentation's bound).
    pub(super) fn tracked(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// The speaker's slot: its own, else a free one, else the
    /// longest-silent speaker's. Every call frees the states idle for
    /// `IDLE` (the scan is 48 slots).
    fn slot(&mut self, speaker: u32, now: Instant) -> usize {
        let (mut own, mut free) = (None, None);
        let mut oldest = (0usize, now);
        for (k, slot) in self.slots.iter_mut().enumerate() {
            match slot {
                Some(s) if s.speaker == speaker => own = Some(k),
                Some(s) if now.saturating_duration_since(s.last_frame) >= IDLE => {
                    *slot = None;
                    free.get_or_insert(k);
                }
                Some(s) => {
                    if s.last_frame < oldest.1 {
                        oldest = (k, s.last_frame);
                    }
                }
                None => {
                    free.get_or_insert(k);
                }
            }
        }
        if let Some(k) = own {
            return k;
        }
        let k = free.unwrap_or(oldest.0);
        self.slots[k] = Some(Slot {
            speaker,
            last_frame: now,
            last_voiced: None,
            level: 0.0,
            gain: 1.0,
            limiter: 1.0,
        });
        k
    }
}

#[cfg(test)]
#[path = "normalize_tests.rs"]
mod tests;
