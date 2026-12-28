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

/// Below this level a sample is scaled as it is; above it the soft clip
/// bends it towards full scale (3/4 of full scale).
const KNEE: f32 = 24_576.0;
/// Full scale, never passed (and never `i16::MIN`, so nothing wraps).
const FULL: f32 = 32_767.0;

/// One sample past the gain, soft clipped: unchanged up to [`KNEE`], then
/// bent smoothly (no corner: slope 1 at the knee) towards [`FULL`], which it
/// never reaches. A function of the sample alone, so it keeps no state per
/// viewer and has no edge at a frame boundary.
fn soft_clip(x: f32) -> f32 {
    let level = x.abs();
    if level <= KNEE {
        return x;
    }
    let room = FULL - KNEE;
    (KNEE + room * ((level - KNEE) / room).tanh()).copysign(x)
}

/// One 20 ms PCM16 frame at `db`, never hard clipped: each sample is scaled
/// and soft clipped on its own (`soft_clip`), so quiet audio is scaled as it
/// is and loud audio bends towards full scale without passing it, with no
/// gain step between frames. 0 dB (or a value outside `RANGE_DB`, clamped)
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
    let gain = 10f32.powf(db / 20.0);
    let mut out = Vec::with_capacity(pcm.len());
    for b in pcm.chunks_exact(2) {
        let sample = f32::from(i16::from_le_bytes([b[0], b[1]]));
        let scaled = soft_clip(sample * gain).round().clamp(-FULL, FULL) as i16;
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
        // +12 dB on a peak of 20000 would be 79600: each sample is soft
        // clipped below full scale, louder input still louder (no flat top
        // at the knee), and audio below the knee scaled as it is.
        let pcm = frame(&[20000, -10000, 5000]);
        let out = read(&apply(&pcm, 12.0));
        assert!(out[0] > -out[1], "{out:?}");
        assert!(-out[1] > 24576, "{out:?}");
        assert_eq!(out[2], 19905, "below the knee: scaled as it is");
        // Full-scale negative audio is not wrapped either.
        let pcm = frame(&[i16::MIN, 100]);
        let out = read(&apply(&pcm, 12.0));
        assert!(out[0] == -32767 && out[1] == 398, "{out:?}");
    }

    #[test]
    fn a_loud_frame_has_no_hard_edge_at_the_frame_boundary() {
        // The same audio level on both sides of a frame boundary, the second
        // frame with a loud peak later on: the samples at the boundary come
        // out the same (no per-frame gain step), and nothing passes full
        // scale.
        let quiet = frame(&[4000; 960]);
        let mut loud = vec![4000i16; 960];
        loud[480] = 30000;
        loud[481] = -30000;
        let loud = frame(&loud);
        let a = read(&apply(&quiet, 12.0));
        let b = read(&apply(&loud, 12.0));
        assert_eq!(a[959], b[0], "edge at the frame boundary");
        assert!(
            b.iter().all(|s| *s > i16::MIN),
            "never wrapped past full scale: {b:?}"
        );
        assert!(b[480] > b[0] && b[481] < -b[0], "the peak stays the peak");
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
