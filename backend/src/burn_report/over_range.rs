//! Over-range stretches of a load-cell channel (±Inf markers): short ones are
//! bridged by the curve, longer ones are reported gaps (docs/apogee-planner.md
//! section 8).
use super::merge::Sample;

/// An over-range stretch this short is bridged by the curve (its samples are
/// left out and the neighbours carry the curve): at most this many samples
/// and this long. 2 samples / 5 ms at the DAQ's 1 kHz raw rate is a quarter
/// of the 20 ms publish bin and far below the motor's ~100 ms thrust rise,
/// so leaving it out changes the impulse by well under 0.1 %; anything
/// longer can hide the thrust peak and is reported as a gap instead.
pub(crate) const OVER_RANGE_BRIDGE_MAX_SAMPLES: usize = 2;
pub(crate) const OVER_RANGE_BRIDGE_MAX_MS: i64 = 5;

/// One over-range stretch of a channel: consecutive over-range samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OverRangeGap {
    pub start_ms: i64,
    pub end_ms: i64,
    pub samples: usize,
    pub low: bool,
}

impl OverRangeGap {
    pub(crate) fn bridged(&self) -> bool {
        self.samples <= OVER_RANGE_BRIDGE_MAX_SAMPLES
            && self.end_ms - self.start_ms <= OVER_RANGE_BRIDGE_MAX_MS
    }
}

/// Over-range stretches of a time-sorted series whose over-range samples are
/// ±Inf markers.
pub(crate) fn over_range_gaps(series: &[Sample]) -> Vec<OverRangeGap> {
    let mut gaps: Vec<OverRangeGap> = Vec::new();
    let mut open = false;
    for s in series {
        if s.value.is_infinite() {
            match gaps.last_mut() {
                Some(gap) if open => {
                    gap.end_ms = s.t_ms;
                    gap.samples += 1;
                    gap.low |= s.value < 0.0;
                }
                _ => gaps.push(OverRangeGap {
                    start_ms: s.t_ms,
                    end_ms: s.t_ms,
                    samples: 1,
                    low: s.value < 0.0,
                }),
            }
            open = true;
        } else {
            open = false;
        }
    }
    gaps
}
