//! Stream voice levelling: a per-speaker loudness normaliser for the
//! stream's (programme) audio only (docs/backend/crew-voice.md, "Stream
//! voice levelling").
//!
//! Every source that enters the stream's audio history (each crew member,
//! the RRLS radio and each commentary microphone) is its own speaker with
//! its own state. Per 20 ms frame:
//!
//! 1. Voice or not: a frame is voice when its RMS is at least -50 dBFS and
//!    6 dB over the speaker's noise floor. The floor (never below -56 dBFS)
//!    follows the quietest
//!    frames at once and rises 3 dB/s otherwise, so steady room, fan or wind
//!    noise stops counting as voice within seconds, while speech, with its
//!    pauses between syllables, keeps the floor low.
//! 2. Level: voice frames move the speaker's level, in dB (a single pop
//!    moves it about 1.5 dB): the first ten are averaged (no single frame
//!    seeds it), then a 0.4 s attack and a 3 s release, so a shouted second
//!    or a pop fades out of it again.
//! 3. Gain: target - level, held within ±18 dB. 250 ms after the last voice
//!    frame the gain is at most 1 (never a boost), so silence and noise are
//!    not pumped up between phrases or on an open microphone with nobody
//!    talking; a speaker's first frames use unity gain until it has spoken.
//! 4. Limiter: the frame's peak may not pass the speaker's share of the
//!    mix ceiling (-1 dBFS split over the speakers heard in the last
//!    second, at most half of it for one speaker), with an instant attack
//!    and a 60 ms release, and every sample is clamped to that share. The
//!    stream page adds the speakers' frames together, so the shares keep
//!    their sum within full scale.
//!
//!    In a frame where the limiter cuts the gain, the frame starts at the
//!    cut gain, so a loud onset is turned down, not clipped.
//!
//! Otherwise the gain moves in a straight line across each frame, also
//! back to unity when levelling is switched off. State is a fixed array of
//! `MAX_SPEAKERS` slots, no heap: a speaker's slot is freed when it leaves
//! (`forget`), after `IDLE` without frames (a speaker back after that
//! starts afresh), or, when every slot is taken, the longest-silent
//! speaker's slot is reused. Nothing here allocates.
use std::time::{Duration, Instant};

/// Samples per 20 ms frame (16 kHz mono PCM16).
const SAMPLES: usize = super::FRAME_SAMPLES;
const FULL_SCALE: f32 = 32_768.0;
/// The mix's peak ceiling, -1 dBFS.
const CEILING: f32 = 0.891_250_9 * FULL_SCALE;
/// One speaker alone keeps half the ceiling, so a second voice fits.
const MIN_SHARES: usize = 2;
/// Frames under this RMS (-50 dBFS) are silence or noise.
const ABSOLUTE_GATE_DB: f32 = -50.0;
/// A voice frame is at least this far over the speaker's noise floor.
const OVER_FLOOR_DB: f32 = 6.0;
/// The noise floor rises this much per frame (3 dB/s) when not pulled down.
const FLOOR_RISE_DB: f32 = 0.06;
/// The floor's lowest value (-56 dBFS): just under where a frame can be
/// voice, so noise after silence is learnt within about 2 s.
const MIN_FLOOR_DB: f32 = ABSOLUTE_GATE_DB - OVER_FLOOR_DB;
/// Voice frames averaged before the level is smoothed.
const WARMUP: u16 = 10;
/// Gain limits, ±18 dB.
#[cfg(test)]
pub(super) const MAX_GAIN: f32 = 7.943_282;
const MAX_GAIN_DB: f32 = 18.0;
/// Level smoothing per voice frame: 0.4 s attack, 3 s release
/// (1 - e^(-20ms/τ)).
const LEVEL_ATTACK: f32 = 0.048_770_6;
const LEVEL_RELEASE: f32 = 0.006_644_5;
/// Limiter release per frame, in dB (60 ms: the cut shrinks to e^(-1/3)
/// of itself each frame), so a pop ducks the speech after it only briefly.
const LIMITER_RELEASE: f32 = 0.716_531_3;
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
    /// Last voice frame (the hold and the ceiling's share count it).
    last_voiced: Option<Instant>,
    /// Smoothed level of voice frames, dBFS.
    level_db: f32,
    /// Voice frames in the level so far, up to `WARMUP`; 0: not spoken yet.
    warm: u16,
    /// Noise floor, dBFS.
    floor_db: f32,
    /// Gain at the end of the last frame (the next frame starts from it).
    gain: f32,
    /// Limiter gain, ≤ 1.
    limiter: f32,
}

impl Slot {
    fn new(speaker: u32, now: Instant) -> Self {
        Self {
            speaker,
            last_frame: now,
            last_voiced: None,
            level_db: 0.0,
            warm: 0,
            floor_db: ABSOLUTE_GATE_DB,
            gain: 1.0,
            limiter: 1.0,
        }
    }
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

/// Applies a gain moving in a straight line from `start` to `end` across
/// the frame, every sample within `limit`.
fn ramp(pcm: &mut [u8], start: f32, end: f32, limit: f32) {
    let step = (end - start) / SAMPLES as f32;
    for i in 0..SAMPLES {
        let g = start + step * (i + 1) as f32;
        let y = (sample(pcm, i) * g).clamp(-limit, limit);
        pcm[2 * i..2 * i + 2].copy_from_slice(&(y.round() as i16).to_le_bytes());
    }
}

impl Normalizer {
    /// Levels one frame of `speaker` in place (PCM16 little endian, 320
    /// samples). Off: the speaker's first frame returns to unity, then
    /// frames are left as sent.
    pub(super) fn process(
        &mut self,
        speaker: u32,
        pcm: &mut [u8],
        now: Instant,
        settings: Settings,
    ) {
        if pcm.len() != SAMPLES * 2 {
            return;
        }
        if !settings.enabled {
            self.release(speaker, pcm, now);
            return;
        }
        // Analysis: RMS and peak of the frame as sent.
        let (mut energy, mut peak) = (0.0f32, 0.0f32);
        for i in 0..SAMPLES {
            let x = sample(pcm, i);
            energy += x * x;
            peak = peak.max(x.abs());
        }
        let mean_square = energy / (SAMPLES as f32 * FULL_SCALE * FULL_SCALE);
        let frame_db = 10.0 * mean_square.max(1e-12).log10();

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
        let voiced = frame_db >= ABSOLUTE_GATE_DB && frame_db >= slot.floor_db + OVER_FLOOR_DB;
        // Never below MIN_FLOOR_DB: digital silence (a mute, Opus DTX, a
        // closed squelch) must not leave the floor where noise after it
        // takes many seconds to be learnt.
        slot.floor_db = if frame_db < slot.floor_db {
            frame_db
        } else {
            (slot.floor_db + FLOOR_RISE_DB).min(frame_db)
        }
        .max(MIN_FLOOR_DB);
        if voiced {
            slot.last_voiced = Some(now);
            if slot.warm < WARMUP {
                slot.warm += 1;
                slot.level_db += (frame_db - slot.level_db) / f32::from(slot.warm);
            } else {
                let rate = if frame_db > slot.level_db {
                    LEVEL_ATTACK
                } else {
                    LEVEL_RELEASE
                };
                slot.level_db += (frame_db - slot.level_db) * rate;
            }
        }

        // Gain: the target over the level, never a boost after the hold.
        let mut gain = if slot.warm > 0 {
            let db = (settings.target_dbfs - slot.level_db).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
            10f32.powf(db / 20.0)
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
            slot.limiter.powf(LIMITER_RELEASE).min(needed)
        };
        let end = gain * slot.limiter;
        // A cut takes effect from the frame's first sample (no clipping on
        // a loud onset); otherwise a straight line from the last gain.
        let start = if peak * slot.gain > share {
            end
        } else {
            slot.gain
        };
        slot.gain = end;
        ramp(pcm, start, end, share);
    }

    /// Levelling is off: this speaker's frame returns from its gain to unity
    /// in a straight line and its state is dropped; idle states go too.
    fn release(&mut self, speaker: u32, pcm: &mut [u8], now: Instant) {
        for slot in &mut self.slots {
            match slot {
                Some(s) if s.speaker == speaker => {
                    let start = s.gain;
                    *slot = None;
                    if start != 1.0 {
                        ramp(pcm, start, 1.0, FULL_SCALE - 1.0);
                    }
                }
                Some(s) if now.saturating_duration_since(s.last_frame) >= IDLE => *slot = None,
                _ => {}
            }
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
    #[cfg(test)]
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
                Some(s) if s.speaker == speaker => {
                    // Back after IDLE: starts afresh, no stale level.
                    if now.saturating_duration_since(s.last_frame) >= IDLE {
                        *s = Slot::new(speaker, now);
                    }
                    own = Some(k);
                }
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
        self.slots[k] = Some(Slot::new(speaker, now));
        k
    }
}

#[cfg(test)]
#[path = "normalize_tests.rs"]
mod tests;
