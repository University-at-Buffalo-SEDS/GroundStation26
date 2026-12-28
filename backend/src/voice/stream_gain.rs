//! The stream mix's voice levels: one gain for the voice chat (crew and
//! radio) mix and one for the commentary mix in the audience programme
//! (`broadcast.comms_audio_gain_db`, `broadcast.commentary_audio_gain_db`,
//! set by whoever manages the stream; docs/backend/crew-voice.md "Include
//! comms in the audience stream").
//!
//! It is the release stage, the last one: applied to each frame as the
//! programme audio hands it out (`VoiceHub::audience_batch`), after anything
//! done to a speaker's frames before, so a change applies at once, also to
//! audio already in the delay buffer. The crew's own call never passes here.
use std::borrow::Cow;

/// The allowed gain, in dB.
pub(crate) const RANGE_DB: (f32, f32) = (-24.0, 12.0);

/// The programme's two voice mix gains, in dB (0: unchanged).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MixGain {
    pub comms_db: f32,
    pub commentary_db: f32,
}

impl MixGain {
    /// The gain for a frame of the commentary mix or of the voice chat mix.
    pub(crate) fn db(&self, commentary: bool) -> f32 {
        if commentary {
            self.commentary_db
        } else {
            self.comms_db
        }
    }
}

/// Whether `db` is a gain the stream manager may set.
pub(crate) fn valid(db: f32) -> bool {
    db.is_finite() && (RANGE_DB.0..=RANGE_DB.1).contains(&db)
}

/// One 20 ms PCM16 frame at `db`, never clipped: a frame whose peak would
/// pass full scale gets only the gain that brings its peak to full scale
/// (limited, not distorted). 0 dB (or a value outside `RANGE_DB`, clamped)
/// leaves it as it is.
pub(crate) fn apply(pcm: &[u8], db: f32) -> Cow<'_, [u8]> {
    let db = if db.is_finite() {
        db.clamp(RANGE_DB.0, RANGE_DB.1)
    } else {
        0.0
    };
    if db == 0.0 {
        return Cow::Borrowed(pcm);
    }
    let samples = || {
        pcm.chunks_exact(2)
            .map(|b| i32::from(i16::from_le_bytes([b[0], b[1]])))
    };
    let peak = samples().map(i32::abs).max().unwrap_or(0);
    let mut gain = 10f32.powf(db / 20.0);
    if peak > 0 {
        gain = gain.min(f32::from(i16::MAX) / peak as f32);
    }
    let mut out = Vec::with_capacity(pcm.len());
    for sample in samples() {
        let scaled = (sample as f32 * gain).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&scaled.to_le_bytes());
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }
    fn read(pcm: &[u8]) -> Vec<i16> {
        pcm.chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    #[test]
    fn zero_db_leaves_the_frame_as_it_is() {
        let pcm = frame(&[1, -2, 300]);
        assert!(matches!(apply(&pcm, 0.0), Cow::Borrowed(_)));
    }

    #[test]
    fn the_gain_scales_quiet_audio_both_ways() {
        let pcm = frame(&[1000, -1000, 0]);
        assert_eq!(read(&apply(&pcm, -6.0206)), vec![500, -500, 0]);
        assert_eq!(read(&apply(&pcm, 6.0206)), vec![2000, -2000, 0]);
    }

    #[test]
    fn a_loud_frame_is_limited_to_full_scale_never_clipped() {
        // +12 dB on a peak of 20000 would be 79600: the frame gets the gain
        // that brings its peak to full scale, its shape kept (no flat top).
        let pcm = frame(&[20000, -10000, 5000]);
        assert_eq!(read(&apply(&pcm, 12.0)), vec![32767, -16384, 8192]);
        // Full-scale negative audio is not wrapped either.
        let pcm = frame(&[i16::MIN, 100]);
        let out = read(&apply(&pcm, 12.0));
        assert!(out[0] <= -32767 && out[1] == 100, "{out:?}");
    }

    #[test]
    fn out_of_range_or_broken_values_are_clamped_or_ignored() {
        let pcm = frame(&[100]);
        assert_eq!(read(&apply(&pcm, f32::NAN)), vec![100]);
        assert_eq!(read(&apply(&pcm, 40.0)), read(&apply(&pcm, 12.0)));
        assert!(!valid(12.5) && !valid(-24.5) && !valid(f32::INFINITY));
        assert!(valid(-24.0) && valid(0.0) && valid(12.0));
    }

    #[test]
    fn each_mix_has_its_own_gain() {
        let gain = MixGain {
            comms_db: -6.0,
            commentary_db: 3.0,
        };
        assert_eq!(gain.db(false), -6.0);
        assert_eq!(gain.db(true), 3.0);
    }
}
