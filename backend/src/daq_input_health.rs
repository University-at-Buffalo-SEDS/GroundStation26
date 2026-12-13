//! DAQ live input faults (DAQ_INPUT_HEALTH): decode, operator alerts and the
//! DAQ input-health block under Board status.
//!
//! These are warnings. Nothing here gates an operator command: interlocks
//! that already depend on a sensor (e.g. fill mass from a railed load cell,
//! which the live conversion withholds) keep their own behaviour.
//!
//! Wire format (DAQ-Board Core/Inc/daq_input_faults.h), version 3, 27 UInt32
//! words (version 2 sent the first 18, version 1 the first 10):
//! 0 version | flags, 1 active | latched masks, 2-5 u16 episode counters,
//! 6 VMAIN min|now, 7 chamber min|now, 8 P6 imbalance max|common now,
//! 9 supply level|chamber level; all in mV, 0xFFFF = no reading.
//! 10-13 noise (uV, u16, 0xFFFF none) | drift (uV/min, i16, 0x8000 none) of
//! KG1000, selected KG50, chamber PT, excitation; 14 excitation min|now (mV);
//! 15 MCP3564R frames skipped | slot items skipped; 16 scans restarted |
//! device recoveries; 17 latest fast-scan end | slot end (us in the frame).
//! Version 3 (28 words) adds faults 8 VDDA_HIGH / 9 VDDA_LOW (bits 8/9 of word 1's
//! masks) and: 18 ADC over-range now (bits 0-9) | latched since the previous
//! report (bits 16-25); 19 direction of the now bits (set = below -full
//! scale); 20-24 per-channel over-range conversion counters since boot, u16,
//! wrapping (CH0|CH1, CH2|CH3, CH4|CH5, CH6|CH7, die temperature|P6 x16);
//! 25 VDDA max since the previous report | now (mV, 0xFFFF none); 26 episode
//! counters of faults 8 | 9; 27 applied MCP3564R reference mV (low 16) |
//! bit 16 from the station this boot, bit 17 restored from flash (neither:
//! the compiled nominal 2.4 V).
use crate::types::{DaqAdcChannelStatus, DaqInputFaultStatus, DaqInputHealthStatus, Volts};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

pub const WORDS: usize = 28;
pub const WORDS_V2: usize = 18;
pub const WORDS_V1: usize = 10;
const VERSION: u32 = 3;
const NO_MV: u16 = 0xFFFF;
/// Re-alert on a fault no sooner than this after its last alert, so an input
/// that flaps cannot flood the alert list (same holdoff as the rail alert).
pub const ALERT_HOLDOFF_MS: i64 = 30_000;
/// Supply dips are counted over this window in the alert text.
pub const DIP_WINDOW_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    SupplyLow = 0,
    Kg1000HighRail,
    Kg1000LowRail,
    Kg50HighRail,
    Kg50LowRail,
    P6LegImbalance,
    P6CommonMode,
    ChamberNoSignal,
    /// STM32 VDDA (+3V3A, from VREFINT) above 3.45 V (clears below 3.42 V).
    VddaHigh,
    /// VDDA below 3.15 V (clears above 3.18 V).
    VddaLow,
}

pub const FAULTS: [Fault; 10] = [
    Fault::SupplyLow,
    Fault::Kg1000HighRail,
    Fault::Kg1000LowRail,
    Fault::Kg50HighRail,
    Fault::Kg50LowRail,
    Fault::P6LegImbalance,
    Fault::P6CommonMode,
    Fault::ChamberNoSignal,
    Fault::VddaHigh,
    Fault::VddaLow,
];

impl Fault {
    pub fn bit(self) -> u16 {
        1 << self as u16
    }
    pub fn key(self) -> &'static str {
        match self {
            Fault::SupplyLow => "supply_low",
            Fault::Kg1000HighRail => "kg1000_high_rail",
            Fault::Kg1000LowRail => "kg1000_low_rail",
            Fault::Kg50HighRail => "kg50_high_rail",
            Fault::Kg50LowRail => "kg50_low_rail",
            Fault::P6LegImbalance => "p6_leg_imbalance",
            Fault::P6CommonMode => "p6_common_mode",
            Fault::ChamberNoSignal => "chamber_no_signal",
            Fault::VddaHigh => "vdda_high",
            Fault::VddaLow => "vdda_low",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Fault::SupplyLow => "DAQ supply (VMAIN) low",
            Fault::Kg1000HighRail => "1000 kg load cell at ADC full scale",
            Fault::Kg1000LowRail => "1000 kg load cell at amplifier low rail",
            Fault::Kg50HighRail => "50 kg load cell at high rail",
            Fault::Kg50LowRail => "50 kg load cell at low rail",
            Fault::P6LegImbalance => "50 kg P6 sense legs disagree",
            Fault::P6CommonMode => "50 kg P6 bridge excitation",
            Fault::ChamberNoSignal => "Chamber pressure transducer no signal",
            Fault::VddaHigh => "DAQ +3V3A (VDDA) high",
            Fault::VddaLow => "DAQ +3V3A (VDDA) low",
        }
    }
    pub fn advice(self) -> &'static str {
        match self {
            Fault::SupplyLow => {
                "Check the DAQ power/ground connector; every load-cell and chamber reading shifts while VMAIN is low."
            }
            Fault::Kg1000HighRail => "Check the P7 load-cell wiring and the DAQ supply.",
            Fault::Kg1000LowRail => "Open bridge lead: check the P7 load-cell connector.",
            Fault::Kg50HighRail | Fault::Kg50LowRail => {
                "Check the 50 kg load-cell wiring and the DAQ supply."
            }
            Fault::P6LegImbalance => {
                "One sense lead is intermittent: check the P6 connector (S+ is P6/3)."
            }
            Fault::P6CommonMode => {
                "Both legs moved together: bridge excitation or both sense leads lost; check P6."
            }
            Fault::ChamberNoSignal => {
                "Check P4 wiring (signal P4/3) and +12VA excitation on P4/6. If no chamber PT is connected, mark it not installed."
            }
            Fault::VddaHigh => {
                "Most likely clamp current injected by a saturated analog input (e.g. KG1000 over range): bring the input back in range; if it persists with every input in range, check the +3V3A regulator."
            }
            Fault::VddaLow => {
                "Check the DAQ +3V3A regulator and its load; ADC1 supply readings are corrected by the measured VDDA."
            }
        }
    }
    /// Live-sample rail alert (b15b54c) owning the same condition, if any.
    fn rail_sensor(self) -> Option<&'static str> {
        match self {
            Fault::Kg1000HighRail | Fault::Kg1000LowRail => {
                Some(crate::loadcell::RAW_LOADCELL_DATA_TYPE_1000KG)
            }
            Fault::Kg50HighRail | Fault::Kg50LowRail => {
                Some(crate::loadcell::RAW_LOADCELL_DATA_TYPE_50KG)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// Wire version (1, 2 or 3).
    pub version: u8,
    pub kg50_p6: bool,
    /// Word 0 bit 10: the DAQ scans P5 (CH4-CH5 x4) as the 1000 kg input.
    /// Its over-range shares bit 0 with AMP1.
    pub kg1000_p5: bool,
    pub chamber_seen: bool,
    pub active: u16,
    pub latched: u16,
    pub episodes: [u16; 10],
    pub vmain_min_mv: Option<u16>,
    pub vmain_mv: Option<u16>,
    pub chamber_min_mv: Option<u16>,
    pub chamber_mv: Option<u16>,
    pub p6_imbalance_max_mv: Option<u16>,
    pub p6_common_mv: Option<u16>,
    pub supply_low_mv: u16,
    pub chamber_floor_mv: u16,
    /// Version 2 and later (None from version-1 firmware).
    pub v2: Option<ReportV2>,
    /// Version 3 (None from older firmware).
    pub v3: Option<ReportV3>,
}

/// Number of over-range channels reported by version 3.
pub const ADC_CHANNELS: usize = 10;

/// DAQ_INPUT_HEALTH v3 over-range bits: (key, label). Bit n = MCP3564R CH n
/// for n = 0..7, 8 = die temperature, 9 = the P6 differential KG50 scan
/// (PGA x16, +-150 mV full scale).
pub const ADC_CHANNEL_NAMES: [(&str, &str); ADC_CHANNELS] = [
    ("kg1000", "KG1000 (CH0)"),
    ("kg50_amp2", "KG50 AMP2 (CH1)"),
    ("p6_plus", "P6 S+ leg (CH2)"),
    ("p6_minus", "P6 S\u{2212} leg (CH3)"),
    ("ch4", "CH4"),
    ("ch5", "CH5"),
    ("chamber", "Chamber PT (CH6)"),
    ("ch7", "CH7 / HVAIN2"),
    ("temperature", "ADC die temperature"),
    ("kg50_p6", "KG50 P6 (\u{d7}16)"),
];
/// Chamber PT bit (DAQ_CHAMBER_ADC_CHANNEL default 6).
pub const CHAMBER_BIT: u8 = 6;
/// Tank-pressure transducers mapped to a DAQ ADC channel. None today: the
/// tank PTs are on the ValveBoard. Any bit listed here alerts CRITICAL
/// whenever it goes over range.
pub const TANK_PRESSURE_BITS: [u8; 0] = [];
/// VDDA/AVDD maximum operating voltage of both the STM32U5 and the MCP3564R
/// (MCP3564R AVDD absolute maximum 4.0 V).
pub const VDDA_OPERATING_MAX_MV: u16 = 3_600;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportV3 {
    /// Channel's most recent conversion over range.
    pub over_now: u16,
    /// Over range at some point since the previous report.
    pub over_latched: u16,
    /// Direction of the now bits: set = below -full scale.
    pub over_low: u16,
    /// Over-range conversions since DAQ boot, u16 wrapping.
    pub over_counts: [u16; ADC_CHANNELS],
    pub vdda_max_mv: Option<u16>,
    pub vdda_mv: Option<u16>,
    /// Applied MCP3564R reference, mV.
    pub mcp_vref_mv: u16,
    pub mcp_vref_source: VrefSource,
}

/// Where the DAQ's applied MCP3564R reference came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VrefSource {
    Station,
    Flash,
    #[default]
    Default,
}

impl VrefSource {
    pub fn key(self) -> &'static str {
        match self {
            VrefSource::Station => "station",
            VrefSource::Flash => "flash",
            VrefSource::Default => "default",
        }
    }
}

/// Reported and station references may differ this much (mV) ...
pub const VREF_MISMATCH_MV: u16 = 5;
/// ... for this long before the station warns.
pub const VREF_MISMATCH_HOLD_MS: i64 = 10_000;

/// Noise and drift of one channel over the DAQ's last 1 s / 60 s.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ChannelNoise {
    pub noise_uv: Option<u16>,
    pub drift_uv_per_min: Option<i16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportV2 {
    /// KG1000, selected KG50, chamber PT, excitation monitor.
    pub noise: [ChannelNoise; 4],
    pub excitation_min_mv: Option<u16>,
    pub excitation_mv: Option<u16>,
    pub frames_skipped: u16,
    pub slots_skipped: u16,
    pub scans_restarted: u16,
    pub device_recoveries: u16,
    pub fast_scan_end_us: u16,
    pub slot_end_us: u16,
}

fn channel_noise(word: u32) -> ChannelNoise {
    let noise = word as u16;
    let drift = (word >> 16) as u16 as i16;
    ChannelNoise {
        noise_uv: (noise != 0xFFFF).then_some(noise),
        drift_uv_per_min: (drift != i16::MIN).then_some(drift),
    }
}

fn mv(value: u32) -> Option<u16> {
    let value = value as u16;
    (value != NO_MV).then_some(value)
}

fn volts(mv: u16) -> String {
    let v = f32::from(mv) / 1000.0;
    if v < 0.1 {
        format!("{v:.2} V")
    } else {
        format!("{v:.1} V")
    }
}

impl Report {
    pub fn decode(words: &[u32]) -> Option<Self> {
        let version = words.first()? & 0xFF;
        let shape = match version {
            1 => WORDS_V1,
            2 => WORDS_V2,
            VERSION => WORDS,
            _ => return None,
        };
        if words.len() != shape || words[0] & !0x7FF != 0 {
            return None;
        }
        let v2 = (version >= 2).then(|| ReportV2 {
            noise: [
                channel_noise(words[10]),
                channel_noise(words[11]),
                channel_noise(words[12]),
                channel_noise(words[13]),
            ],
            excitation_min_mv: mv(words[14]),
            excitation_mv: mv(words[14] >> 16),
            frames_skipped: words[15] as u16,
            slots_skipped: (words[15] >> 16) as u16,
            scans_restarted: words[16] as u16,
            device_recoveries: (words[16] >> 16) as u16,
            fast_scan_end_us: words[17] as u16,
            slot_end_us: (words[17] >> 16) as u16,
        });
        let v3 = (version >= 3).then(|| {
            let mut over_counts = [0u16; ADC_CHANNELS];
            for (i, count) in over_counts.iter_mut().enumerate() {
                *count = (words[20 + i / 2] >> (16 * (i & 1))) as u16;
            }
            ReportV3 {
                over_now: words[18] as u16 & 0x3FF,
                over_latched: (words[18] >> 16) as u16 & 0x3FF,
                over_low: words[19] as u16 & 0x3FF,
                over_counts,
                vdda_max_mv: mv(words[25]),
                vdda_mv: mv(words[25] >> 16),
                mcp_vref_mv: words[27] as u16,
                mcp_vref_source: if words[27] & (1 << 16) != 0 {
                    VrefSource::Station
                } else if words[27] & (1 << 17) != 0 {
                    VrefSource::Flash
                } else {
                    VrefSource::Default
                },
            }
        });
        let mut episodes = [0u16; 10];
        for (i, count) in episodes.iter_mut().enumerate().take(8) {
            *count = (words[2 + i / 2] >> (16 * (i & 1))) as u16;
        }
        let fault_mask = if version >= 3 {
            episodes[8] = words[26] as u16;
            episodes[9] = (words[26] >> 16) as u16;
            0x3FF
        } else {
            0xFF
        };
        Some(Self {
            version: version as u8,
            kg50_p6: words[0] & 0x100 != 0,
            kg1000_p5: words[0] & 0x400 != 0,
            chamber_seen: words[0] & 0x200 != 0,
            active: words[1] as u16 & fault_mask,
            latched: (words[1] >> 16) as u16 & fault_mask,
            episodes,
            vmain_min_mv: mv(words[6]),
            vmain_mv: mv(words[6] >> 16),
            chamber_min_mv: mv(words[7]),
            chamber_mv: mv(words[7] >> 16),
            p6_imbalance_max_mv: mv(words[8]),
            p6_common_mv: mv(words[8] >> 16),
            supply_low_mv: words[9] as u16,
            chamber_floor_mv: (words[9] >> 16) as u16,
            v2,
            v3,
        })
    }

    /// `chamber_pt_installed`: the station's setting; without a chamber PT the
    /// chamber check is not shown.
    pub fn status(&self, received_age_ms: u64, chamber_pt_installed: bool) -> DaqInputHealthStatus {
        DaqInputHealthStatus {
            received_age_ms,
            faults: FAULTS
                .iter()
                .filter(|fault| {
                    // P6 checks apply only while P6 is the selected KG50 input,
                    // the chamber check only once a reading arrived and while
                    // a chamber PT is installed.
                    match fault {
                        Fault::P6LegImbalance | Fault::P6CommonMode => self.kg50_p6,
                        Fault::ChamberNoSignal => self.chamber_seen && chamber_pt_installed,
                        Fault::VddaHigh | Fault::VddaLow => self.v3.is_some(),
                        _ => true,
                    }
                })
                .map(|fault| DaqInputFaultStatus {
                    key: fault.key().into(),
                    label: fault.label().into(),
                    active: self.active & fault.bit() != 0,
                    latched: self.latched & fault.bit() != 0,
                    episodes: self.episodes[*fault as usize],
                    advice: fault.advice().into(),
                })
                .collect(),
            kg50_p6: self.kg50_p6,
            kg1000_p5: self.kg1000_p5,
            chamber_pt_installed,
            vmain_mv: self.vmain_mv,
            vmain_min_mv: self.vmain_min_mv,
            chamber_mv: self.chamber_mv,
            chamber_min_mv: self.chamber_min_mv,
            p6_imbalance_max_mv: self.p6_imbalance_max_mv,
            p6_common_mv: self.p6_common_mv,
            supply_low_mv: self.supply_low_mv,
            chamber_floor_mv: self.chamber_floor_mv,
            kg1000_noise: self.v2.as_ref().map(|v| v.noise[0]),
            kg50_noise: self.v2.as_ref().map(|v| v.noise[1]),
            chamber_noise: self.v2.as_ref().map(|v| v.noise[2]),
            excitation_noise: self.v2.as_ref().map(|v| v.noise[3]),
            excitation_mv: self.v2.as_ref().and_then(|v| v.excitation_mv),
            excitation_min_mv: self.v2.as_ref().and_then(|v| v.excitation_min_mv),
            adc_frames_skipped: self.v2.as_ref().map(|v| v.frames_skipped),
            adc_slots_skipped: self.v2.as_ref().map(|v| v.slots_skipped),
            adc_scans_restarted: self.v2.as_ref().map(|v| v.scans_restarted),
            adc_device_recoveries: self.v2.as_ref().map(|v| v.device_recoveries),
            adc_fast_scan_end_us: self.v2.as_ref().map(|v| v.fast_scan_end_us),
            adc_slot_end_us: self.v2.as_ref().map(|v| v.slot_end_us),
            adc_channels: Vec::new(),
            vdda_v: self
                .v3
                .as_ref()
                .and_then(|v| v.vdda_mv)
                .map(|mv| Volts(f32::from(mv) / 1000.0)),
            vdda_max_v: self
                .v3
                .as_ref()
                .and_then(|v| v.vdda_max_mv)
                .map(|mv| Volts(f32::from(mv) / 1000.0)),
            mcp_vref_v: self
                .v3
                .as_ref()
                .map(|v| Volts(f32::from(v.mcp_vref_mv) / 1000.0)),
            mcp_vref_source: self
                .v3
                .as_ref()
                .map(|v| v.mcp_vref_source.key().to_string()),
        }
    }

    /// Over-range bits (now or latched) in this report.
    pub fn over_range_bits(&self) -> u16 {
        self.v3.as_ref().map_or(0, |v| v.over_now | v.over_latched)
    }

    /// Labels of the channels over range in this report, or "no ADC channel
    /// over range".
    fn over_range_names(&self) -> String {
        let bits = self.over_range_bits();
        let names: Vec<&str> = (0..ADC_CHANNELS)
            .filter(|i| bits & (1 << i) != 0)
            .map(|i| ADC_CHANNEL_NAMES[i].1)
            .collect();
        if names.is_empty() {
            "no ADC channel over range".into()
        } else {
            format!("{} over range", names.join(", "))
        }
    }

    fn kg1000_input(&self) -> &'static str {
        if self.kg1000_p5 {
            "P5 differential"
        } else {
            "P7"
        }
    }

    fn kg50_input(&self) -> &'static str {
        if self.kg50_p6 {
            "P6 differential"
        } else {
            "AMP2/P8"
        }
    }

    /// Plain-language operator text for `fault`. `brief` when the DAQ saw it
    /// only between reports, too short to activate; `dips` counts supply
    /// dips in the last DIP_WINDOW_MS.
    pub fn alert_text(&self, fault: Fault, brief: bool, dips: u32) -> String {
        let count = |n: u32, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        match fault {
            Fault::SupplyLow => {
                let low = self
                    .vmain_min_mv
                    .or(self.vmain_mv)
                    .map_or_else(|| "below its limit".into(), volts);
                let mut text = format!(
                    "DAQ supply dropped to {low} ({} in 60 s, limit {}) — check DAQ power/ground connector. Load-cell and chamber readings shift while it is low.",
                    count(dips.max(1), "dip"),
                    volts(self.supply_low_mv)
                );
                if (self.active | self.latched) & Fault::VddaHigh.bit() != 0 {
                    text.push_str(" +3V3A (VDDA) is high at the same time: the VMAIN reading is now VDDA-corrected (the earlier ~11 V dips were most likely a VDDA measurement artifact).");
                }
                text
            }
            Fault::Kg1000HighRail
            | Fault::Kg1000LowRail
            | Fault::Kg50HighRail
            | Fault::Kg50LowRail => {
                let (cell, rail) = match fault {
                    Fault::Kg1000HighRail => (
                        format!("1000 kg load cell ({})", self.kg1000_input()),
                        if self.kg1000_p5 {
                            "high rail"
                        } else {
                            "ADC full-scale rail"
                        },
                    ),
                    Fault::Kg1000LowRail => (
                        format!("1000 kg load cell ({})", self.kg1000_input()),
                        if self.kg1000_p5 {
                            "low rail"
                        } else {
                            "amplifier low rail"
                        },
                    ),
                    Fault::Kg50HighRail => (
                        format!("50 kg load cell ({})", self.kg50_input()),
                        "high rail",
                    ),
                    _ => (
                        format!("50 kg load cell ({})", self.kg50_input()),
                        "low rail",
                    ),
                };
                let when = if brief { "briefly hit" } else { "is at" };
                format!(
                    "{cell} input {when} its {rail} on the DAQ — {}",
                    fault.advice()
                )
            }
            Fault::P6LegImbalance => {
                let by = self
                    .p6_imbalance_max_mv
                    .map_or_else(String::new, |mv| format!(" by {}", volts(mv)));
                let when = if brief {
                    "briefly disagreed"
                } else {
                    "disagree"
                };
                format!(
                    "50 kg load cell P6 sense legs {when}{by} — one lead is intermittent; check the P6 connector (S+ is P6/3). The 50 kg weight spikes while this lasts."
                )
            }
            Fault::P6CommonMode => {
                let at = self.p6_common_mv.map_or_else(String::new, |mv| {
                    format!(" ({} mean, expected about 1.14 V)", volts(mv))
                });
                format!(
                    "50 kg load cell P6 legs moved together{at} — bridge excitation or both sense leads lost; check P6."
                )
            }
            Fault::ChamberNoSignal => {
                let reads = self
                    .chamber_mv
                    .or(self.chamber_min_mv)
                    .map_or_else(|| "near 0 V".into(), volts);
                // The DAQ raises this only in the launch burn window (T0 + 1.5 s
                // to T0 + 5 s) for the installed 0-5 V PX309, which reads 0 V
                // when vented; at rest it is never reported.
                format!(
                    "Chamber pressure transducer reads {reads} — no signal during the burn; check P4 wiring (signal P4/3) and +12VA excitation on P4/6 (if no chamber PT is connected, mark it not installed)."
                )
            }
            Fault::VddaHigh => {
                let v3 = self.v3.as_ref();
                let mv = v3.and_then(|v| v.vdda_max_mv.max(v.vdda_mv));
                let at = mv.map_or_else(
                    || "above 3.45 V".into(),
                    |mv| format!("{:.2} V", f32::from(mv) / 1000.0),
                );
                let what = if brief { "was briefly high" } else { "high" };
                if mv.is_some_and(|mv| mv > VDDA_OPERATING_MAX_MV) {
                    format!(
                        "DAQ +3V3A {what} ({at}): exceeds the 3.6 V operating limit; hardware stress risk. Likely clamp injection from a saturated analog front end ({}).",
                        self.over_range_names()
                    )
                } else {
                    format!(
                        "DAQ +3V3A {what} ({at}): likely clamp injection from a saturated analog front end (KG1000 over range) — now {}.",
                        self.over_range_names()
                    )
                }
            }
            Fault::VddaLow => {
                let at = self.v3.as_ref().and_then(|v| v.vdda_mv).map_or_else(
                    || "below 3.15 V".into(),
                    |mv| format!("{:.2} V", f32::from(mv) / 1000.0),
                );
                format!("DAQ +3V3A low ({at}) — {}", Fault::VddaLow.advice())
            }
        }
    }

    /// VDDA above the 3.6 V operating limit in this report.
    pub fn vdda_over_operating_limit(&self) -> bool {
        self.v3
            .as_ref()
            .and_then(|v| v.vdda_max_mv.max(v.vdda_mv))
            .is_some_and(|mv| mv > VDDA_OPERATING_MAX_MV)
    }
}

/// An operator alert raised from a DAQ_INPUT_HEALTH report. Derefs to its
/// text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// CRITICAL (station error) rather than a warning.
    pub critical: bool,
    pub text: String,
}

impl std::ops::Deref for Alert {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for Alert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// Station context for an alert decision.
#[derive(Clone, Copy, Debug, Default)]
pub struct Context {
    /// Station setting: a chamber PT is connected.
    pub chamber_pt_installed: bool,
    /// The station's launch clock puts `now` inside the burn window
    /// ([`in_burn_window`]).
    pub in_burn: bool,
    /// The station's MCP3564R reference setting, mV (None: not checked).
    pub station_mcp_vref_mv: Option<u16>,
}

/// The burn window around T0 on the station's launch clock: from 1 s before
/// T0 (igniter and pilot-valve lead) to 20 s after (the longest planned
/// hybrid burn is well under 10 s; the margin covers late ignition and the
/// tail-off). A chamber PT over range inside it is an overpressure or a
/// sensor fault and alerts CRITICAL.
pub const BURN_WINDOW_BEFORE_T0_MS: i64 = 1_000;
pub const BURN_WINDOW_AFTER_T0_MS: i64 = 20_000;

pub fn in_burn_window(t0_ms: Option<i64>, now_ms: i64) -> bool {
    t0_ms.is_some_and(|t0| {
        now_ms >= t0 - BURN_WINDOW_BEFORE_T0_MS && now_ms <= t0 + BURN_WINDOW_AFTER_T0_MS
    })
}

/// Over-range channels are listed this long after their last over-range
/// conversion.
pub const ADC_LIST_WINDOW_MS: i64 = 600_000;
/// `count_recent` covers this window.
pub const ADC_RECENT_WINDOW_MS: i64 = 60_000;

/// Station-side history of one ADC channel's over-range conversions.
#[derive(Clone, Debug, Default)]
struct AdcChannel {
    total: u64,
    /// (time, new conversions) over the last ADC_RECENT_WINDOW_MS.
    recent: VecDeque<(i64, u64)>,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
    now: bool,
    low: bool,
    latched: bool,
    last_alert_ms: Option<i64>,
}

/// Per-DAQ alert debounce: one alert per new episode, at most once per
/// ALERT_HOLDOFF_MS per fault (and per ADC channel), while a fault stays
/// active no repeat. A warning that becomes critical (VDDA above 3.6 V)
/// alerts again once.
#[derive(Default)]
pub struct AlertTracker {
    previous: Option<Report>,
    previous_ms: Option<i64>,
    last_alert_ms: [Option<i64>; 10],
    /// (time, new dips) for the supply dip count.
    dips: VecDeque<(i64, u32)>,
    adc: [AdcChannel; ADC_CHANNELS],
    /// The current VDDA_HIGH episode already alerted at critical level.
    vdda_critical_sent: bool,
    /// Reported reference differing from the station setting since.
    vref_mismatch_since: Option<i64>,
    vref_mismatch_sent: bool,
    vref_last_alert_ms: Option<i64>,
}

impl AlertTracker {
    /// Alerts to raise for `report`, received at `now_ms`. `claim_rail(sensor)`
    /// returns true when the live-sample rail alert has not already told the
    /// operator (and records that this alert did), so a rail is never
    /// announced twice. Without a chamber PT installed (station setting) the
    /// chamber no-signal fault is never announced.
    #[cfg(test)]
    pub fn observe(
        &mut self,
        report: &Report,
        now_ms: i64,
        chamber_pt_installed: bool,
        claim_rail: impl FnMut(&str) -> bool,
    ) -> Vec<Alert> {
        self.observe_in(
            report,
            now_ms,
            Context {
                chamber_pt_installed,
                ..Context::default()
            },
            claim_rail,
        )
    }

    pub fn observe_in(
        &mut self,
        report: &Report,
        now_ms: i64,
        context: Context,
        mut claim_rail: impl FnMut(&str) -> bool,
    ) -> Vec<Alert> {
        let chamber_pt_installed = context.chamber_pt_installed;
        let mut alerts = Vec::new();
        let previous = self.previous.take();
        let previous_ms = self.previous_ms.replace(now_ms);
        // A DAQ reboot restarts its counters: count only what is latched now.
        let restarted = previous.as_ref().is_none_or(|p| {
            report
                .episodes
                .iter()
                .zip(p.episodes.iter())
                .any(|(now, before)| now < before)
                || p.version != report.version
        });
        let new_episodes = |fault: Fault| -> u32 {
            let i = fault as usize;
            match &previous {
                Some(p) if !restarted => u32::from(report.episodes[i].wrapping_sub(p.episodes[i])),
                _ => u32::from(report.latched & fault.bit() != 0),
            }
        };
        self.dips
            .retain(|(at, _)| now_ms.saturating_sub(*at) < DIP_WINDOW_MS && *at <= now_ms);
        let supply_new = new_episodes(Fault::SupplyLow);
        if supply_new > 0 {
            self.dips.push_back((now_ms, supply_new));
        }
        let dips: u32 = self.dips.iter().map(|(_, n)| n).sum();
        let was_active = previous.as_ref().map_or(0, |p| p.active);
        for fault in FAULTS {
            let active = report.active & fault.bit() != 0;
            let started = active && was_active & fault.bit() == 0;
            let brief = !active && new_episodes(fault) > 0;
            if fault == Fault::VddaHigh {
                if !active && !brief {
                    self.vdda_critical_sent = false;
                }
                // Escalation: an alerted VDDA_HIGH episode that now exceeds
                // the operating limit alerts once more, critical.
                if (active || brief)
                    && report.vdda_over_operating_limit()
                    && !self.vdda_critical_sent
                {
                    self.vdda_critical_sent = true;
                    self.last_alert_ms[fault as usize] = Some(now_ms);
                    alerts.push(Alert {
                        critical: true,
                        text: report.alert_text(fault, brief, dips),
                    });
                    continue;
                }
            }
            // A chamber or excitation reading is a steady condition: only an
            // active (debounced) fault is worth an alert.
            if !(started || brief && !matches!(fault, Fault::ChamberNoSignal | Fault::P6CommonMode))
            {
                continue;
            }
            if fault == Fault::ChamberNoSignal && !chamber_pt_installed {
                continue;
            }
            let i = fault as usize;
            if let Some(sensor) = fault.rail_sensor() {
                if !claim_rail(sensor) {
                    continue;
                }
            } else if self.last_alert_ms[i]
                .is_some_and(|last| now_ms >= last && now_ms - last < ALERT_HOLDOFF_MS)
            {
                continue;
            }
            self.last_alert_ms[i] = Some(now_ms);
            alerts.push(Alert {
                critical: false,
                text: report.alert_text(fault, brief, dips),
            });
        }
        alerts.extend(self.observe_adc(
            report,
            previous.as_ref(),
            restarted,
            previous_ms,
            now_ms,
            context,
        ));
        alerts.extend(self.observe_vref(report, now_ms, context));
        self.previous = Some(report.clone());
        alerts
    }

    /// Over-range bookkeeping and alerts for a version-3 report.
    fn observe_adc(
        &mut self,
        report: &Report,
        previous: Option<&Report>,
        restarted: bool,
        previous_ms: Option<i64>,
        now_ms: i64,
        context: Context,
    ) -> Vec<Alert> {
        let mut alerts = Vec::new();
        let Some(v3) = report.v3.as_ref() else {
            for channel in &mut self.adc {
                channel.now = false;
                channel.latched = false;
                channel.first_ms = None;
            }
            return alerts;
        };
        let before = previous.and_then(|p| p.v3.as_ref());
        for (bit, channel) in self.adc.iter_mut().enumerate() {
            let mask = 1u16 << bit;
            let now = v3.over_now & mask != 0;
            let latched = v3.over_latched & mask != 0;
            // Counters wrap modulo 2^16; after a DAQ reboot (counters back
            // near zero) everything counted since boot is new.
            let new = match before {
                Some(b) if !restarted => {
                    u64::from(v3.over_counts[bit].wrapping_sub(b.over_counts[bit]))
                }
                _ => u64::from(v3.over_counts[bit]),
            };
            let new = if new == 0 && (now || latched) { 1 } else { new };
            channel
                .recent
                .retain(|(at, _)| *at <= now_ms && now_ms - *at < ADC_RECENT_WINDOW_MS);
            if new > 0 {
                channel.total = channel.total.saturating_add(new);
                channel.recent.push_back((now_ms, new));
            }
            let seen = now || latched || new > 0;
            let started = seen && channel.first_ms.is_none();
            if started {
                // It began after the previous report (within one report
                // interval); without one, now.
                channel.first_ms = Some(previous_ms.filter(|p| *p <= now_ms).unwrap_or(now_ms));
            }
            if seen {
                channel.last_ms = Some(now_ms);
            }
            channel.now = now;
            channel.latched = latched;
            if now {
                channel.low = v3.over_low & mask != 0;
            }
            if started {
                let due = channel
                    .last_alert_ms
                    .is_none_or(|last| now_ms < last || now_ms - last >= ALERT_HOLDOFF_MS);
                let critical =
                    (bit as u8 == CHAMBER_BIT && context.in_burn && context.chamber_pt_installed)
                        || TANK_PRESSURE_BITS.contains(&(bit as u8));
                // A critical over range is never held off.
                if due || critical {
                    channel.last_alert_ms = Some(now_ms);
                    let first = channel.first_ms.unwrap_or(now_ms);
                    alerts.push(Alert {
                        critical,
                        text: adc_alert_text(bit, channel.low, now, now_ms - first, new, critical),
                    });
                }
            }
            if !now {
                // Back in range (or only latched between reports): the
                // episode ends.
                channel.first_ms = None;
            }
        }
        alerts
    }

    /// One warning when the DAQ's applied reference differs from the
    /// station's setting by more than VREF_MISMATCH_MV for VREF_MISMATCH_HOLD_MS.
    fn observe_vref(&mut self, report: &Report, now_ms: i64, context: Context) -> Option<Alert> {
        let (Some(v3), Some(station)) = (report.v3.as_ref(), context.station_mcp_vref_mv) else {
            self.vref_mismatch_since = None;
            return None;
        };
        if v3.mcp_vref_mv.abs_diff(station) <= VREF_MISMATCH_MV {
            self.vref_mismatch_since = None;
            self.vref_mismatch_sent = false;
            return None;
        }
        let since = *self.vref_mismatch_since.get_or_insert(now_ms);
        let due = self
            .vref_last_alert_ms
            .is_none_or(|last| now_ms < last || now_ms - last >= ALERT_HOLDOFF_MS);
        if self.vref_mismatch_sent || now_ms - since < VREF_MISMATCH_HOLD_MS || !due {
            return None;
        }
        self.vref_mismatch_sent = true;
        self.vref_last_alert_ms = Some(now_ms);
        Some(Alert {
            critical: false,
            text: format!(
                "DAQ MCP3564R reference is {:.3} V ({}) but the station setting is {:.3} V — every DAQ load-cell and chamber volt is scaled by the wrong reference until the DAQ applies the station value (check the DAQ link and the MCP3564R reference setting).",
                f32::from(v3.mcp_vref_mv) / 1000.0,
                match v3.mcp_vref_source {
                    VrefSource::Station => "from the station",
                    VrefSource::Flash => "restored from flash",
                    VrefSource::Default => "compiled nominal",
                },
                f32::from(station) / 1000.0
            ),
        })
    }

    /// Channels over range now or within ADC_LIST_WINDOW_MS of `now_ms`.
    pub fn adc_channels(&self, now_ms: i64) -> Vec<DaqAdcChannelStatus> {
        self.adc
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.now
                    || c.last_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) < ADC_LIST_WINDOW_MS)
            })
            .map(|(bit, c)| DaqAdcChannelStatus {
                key: ADC_CHANNEL_NAMES[bit].0.into(),
                label: ADC_CHANNEL_NAMES[bit].1.into(),
                bit: bit as u8,
                over_range_now: c.now,
                low: c.low,
                latched: c.latched,
                count_total: c.total,
                count_recent: c
                    .recent
                    .iter()
                    .filter(|(at, _)| *at <= now_ms && now_ms - *at < ADC_RECENT_WINDOW_MS)
                    .map(|(_, n)| n)
                    .sum(),
                first_over_range_ms: c.first_ms,
                last_over_range_ms: c.last_ms,
            })
            .collect()
    }
}

/// "DAQ ADC over range: KG1000 (CH0) for 1.0 s (above +full scale, 812
/// conversions)".
fn adc_alert_text(
    bit: usize,
    low: bool,
    now: bool,
    for_ms: i64,
    conversions: u64,
    critical: bool,
) -> String {
    let label = ADC_CHANNEL_NAMES[bit].1;
    let side = if low {
        "below \u{2212}full scale"
    } else {
        "above +full scale"
    };
    let duration = if now {
        format!("for {:.1} s", for_ms.max(0) as f64 / 1000.0)
    } else {
        "briefly".to_string()
    };
    let n = format!(
        "{conversions} conversion{}",
        if conversions == 1 { "" } else { "s" }
    );
    let mut text = format!("DAQ ADC over range: {label} {duration} ({side}, {n})");
    if critical {
        if bit as u8 == CHAMBER_BIT {
            text.push_str(" during the burn — overpressure or sensor fault. Chamber pressure is not measured while it lasts.");
        } else {
            text.push_str(" — tank pressure is not measured: overpressure or sensor fault.");
        }
    } else {
        text.push_str(" — its value is shown as OVR, not a number, until it returns to range.");
    }
    text
}

static TRACKERS: OnceLock<Mutex<HashMap<String, AlertTracker>>> = OnceLock::new();

/// Alerts for a DAQ_INPUT_HEALTH report from `sender`, debounced per sender.
pub fn observe_alerts(
    sender: &str,
    report: &Report,
    now_ms: i64,
    context: Context,
    claim_rail: impl FnMut(&str) -> bool,
) -> Vec<Alert> {
    TRACKERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .entry(crate::types::canonical_sender_id(sender.trim()).to_owned())
        .or_default()
        .observe_in(report, now_ms, context, claim_rail)
}

/// The over-range channel list for `sender` (empty before any v3 report).
pub fn adc_channels(sender: &str, now_ms: i64) -> Vec<DaqAdcChannelStatus> {
    TRACKERS
        .get()
        .and_then(|t| {
            t.lock().ok().and_then(|t| {
                t.get(crate::types::canonical_sender_id(sender.trim()))
                    .map(|t| t.adc_channels(now_ms))
            })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
