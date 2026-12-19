//! The load-cell input defaults follow the DAQ firmware: the 50 kg cell on P6
//! and the 1000 kg cell on P5. Files written before that were on AMP2 and
//! AMP1 by default. Loading such a file once (`input_defaults_revision` below
//! `INPUT_DEFAULTS_REVISION`) moves a cell to its new default only when
//! nothing in the file shows that a person chose or used the old input:
//!
//! - it is still on the old default input;
//! - it was never switched: no saved profile of another input (every switch
//!   saves one) and, for the 1000 kg cell, no selection stamp (the selection
//!   route stamps it; the 50 kg stamp is filled in at every load, so it says
//!   nothing) and no archived input profiles;
//! - it holds no calibration of its own on that input: no points, no zero,
//!   no thermal, noise or capture records, and only the identity fit a new
//!   file carries.
//!
//! A cell with a calibration on its old default input stays there: that
//! calibration was made on that input and never applies to the other one.
//! Every later selection, including one back to AMP2 or AMP1, is kept,
//! because the file then carries the current revision and is never examined
//! again.

use super::*;

/// The input defaults new files are written under. 1: KG50 on P6, KG1000 on P5.
pub const INPUT_DEFAULTS_REVISION: u32 = 1;

/// A calibration file without `kg50_input` was written under the AMP2 default.
pub(super) fn legacy_kg50_input() -> Kg50Input {
    Kg50Input::Amp2
}

/// A calibration file without `kg1000_input` was written under the AMP1 default.
pub(super) fn legacy_kg1000_input() -> Kg1000Input {
    Kg1000Input::Amp1
}

/// What each cell did when a file written under the old defaults was loaded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputDefaultsMigration {
    pub kg50_moved: bool,
    pub kg1000_moved: bool,
}

/// Move a file written under the AMP2/AMP1 defaults to P6/P5 where it still
/// holds an untouched default (module comment), then mark it current. A file
/// already at `INPUT_DEFAULTS_REVISION` is left alone.
pub fn migrate_input_defaults(cfg: &mut LoadcellCalibrationFile) -> InputDefaultsMigration {
    let mut result = InputDefaultsMigration::default();
    if cfg.input_defaults_revision >= INPUT_DEFAULTS_REVISION {
        return result;
    }
    if kg50_on_untouched_old_default(cfg) {
        cfg.extra_channels.remove("kg50");
        cfg.thermal.remove("KG50");
        cfg.noise.remove("KG50");
        cfg.temperature_captures.remove("KG50");
        cfg.kg50_input = Kg50Input::P6Differential;
        // A new revision, so the DAQ's cached AMP2 value from this station
        // cannot outrank it.
        cfg.kg50_input_stamp_ms = crate::telemetry_task::get_current_timestamp_ms()
            .max(cfg.kg50_input_stamp_ms.saturating_add(1));
        result.kg50_moved = true;
    }
    if kg1000_on_untouched_old_default(cfg) {
        // `ch1` keeps the identity fit a new file has on P5.
        cfg.kg1000_input = Kg1000Input::P5Differential;
        result.kg1000_moved = true;
    }
    cfg.input_defaults_revision = INPUT_DEFAULTS_REVISION;
    if result.kg50_moved || result.kg1000_moved {
        normalize_calibration(cfg);
        log::info!(
            "load-cell input defaults: 50 kg {}, 1000 kg {}",
            if result.kg50_moved {
                "moved from AMP2 to P6"
            } else {
                "kept"
            },
            if result.kg1000_moved {
                "moved from AMP1 to P5"
            } else {
                "kept"
            },
        );
    }
    result
}

fn kg50_on_untouched_old_default(cfg: &LoadcellCalibrationFile) -> bool {
    cfg.kg50_input == Kg50Input::Amp2
        && cfg.kg50_input_profiles.is_empty()
        && cfg.extra_channels.get("kg50").is_none_or(channel_untouched)
        && sensor_extras_empty(cfg, "KG50")
}

fn kg1000_on_untouched_old_default(cfg: &LoadcellCalibrationFile) -> bool {
    cfg.kg1000_input == Kg1000Input::Amp1
        && cfg.kg1000_input_stamp_ms == 0
        && cfg.kg1000_profiles.is_empty()
        && !cfg.has_local_kg1000_archive()
        && cfg.extra_channels.get("ch1").is_none_or(channel_untouched)
        && linear_untouched(&cfg.ch1)
        && cfg.ch1_zero_raw.is_none()
        && cfg.points_ch1.is_empty()
        && cfg.ch1_fit.as_ref().is_none_or(fit_untouched)
        && sensor_extras_empty(cfg, "KG1000")
}

fn sensor_extras_empty(cfg: &LoadcellCalibrationFile, sensor: &str) -> bool {
    !cfg.thermal.contains_key(sensor)
        && !cfg.noise.contains_key(sensor)
        && cfg
            .temperature_captures
            .get(sensor)
            .is_none_or(Vec::is_empty)
}

fn channel_untouched(channel: &GenericCalibrationChannel) -> bool {
    channel.points.is_empty()
        && channel.zero_raw.is_none()
        && channel.zero_changed_ms.is_none()
        && linear_untouched(&channel.linear)
        && channel.fit.as_ref().is_none_or(fit_untouched)
}

/// No fit, or the identity a new file carries.
fn linear_untouched(linear: &ChannelLinear) -> bool {
    matches!((linear.m, linear.b), (None, None) | (Some(1.0), Some(0.0)))
}

fn fit_untouched(fit: &FitMeta) -> bool {
    matches!(fit.fit_type.as_deref(), None | Some("linear"))
        && [fit.a, fit.b, fit.c, fit.d, fit.e, fit.x0]
            .iter()
            .all(Option::is_none)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file as the station wrote it under the old defaults.
    fn old_default_file() -> LoadcellCalibrationFile {
        let mut cfg: LoadcellCalibrationFile =
            serde_json::from_value(serde_json::json!({"version": CALIBRATION_VERSION})).unwrap();
        cfg.kg50_input_stamp_ms = 1_000;
        normalize_calibration(&mut cfg);
        cfg
    }

    fn calibrated(m: f32) -> GenericCalibrationChannel {
        GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(m),
                b: Some(0.0),
            },
            zero_raw: Some(0.01),
            points: vec![CalibrationPoint {
                expected: 10.0,
                raw: 0.02,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn new_files_use_the_daq_defaults() {
        let cfg = LoadcellCalibrationFile::default();
        assert_eq!(cfg.kg50_input, Kg50Input::P6Differential);
        assert_eq!(cfg.kg1000_input, Kg1000Input::P5Differential);
        assert_eq!(cfg.input_defaults_revision, INPUT_DEFAULTS_REVISION);
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["kg50_input"], "p6_differential");
        assert_eq!(saved["kg1000_input"], "p5_differential");
        assert_eq!(saved["input_defaults_revision"], INPUT_DEFAULTS_REVISION);
    }

    #[test]
    fn a_file_without_the_fields_reads_as_the_old_defaults() {
        let cfg: LoadcellCalibrationFile = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.kg50_input, Kg50Input::Amp2);
        assert_eq!(cfg.kg1000_input, Kg1000Input::Amp1);
        assert_eq!(cfg.input_defaults_revision, 0);
    }

    #[test]
    fn untouched_old_defaults_move_to_p6_and_p5() {
        let mut cfg = old_default_file();
        let moved = migrate_input_defaults(&mut cfg);
        assert_eq!(
            moved,
            InputDefaultsMigration {
                kg50_moved: true,
                kg1000_moved: true
            }
        );
        assert_eq!(cfg.kg50_input, Kg50Input::P6Differential);
        assert_eq!(cfg.kg1000_input, Kg1000Input::P5Differential);
        assert!(
            cfg.kg50_input_stamp_ms > 1_000,
            "a new revision outranks AMP2"
        );
        assert_eq!(cfg.input_defaults_revision, INPUT_DEFAULTS_REVISION);
        // The same calibration a new file holds.
        let fresh = {
            let mut fresh = LoadcellCalibrationFile::default();
            normalize_calibration(&mut fresh);
            fresh
        };
        assert_eq!(
            cfg.extra_channels.keys().collect::<Vec<_>>(),
            fresh.extra_channels.keys().collect::<Vec<_>>()
        );
        assert!(cfg.kg50_input_profiles.is_empty() && cfg.kg1000_profiles.is_empty());
    }

    #[test]
    fn a_calibration_on_the_old_default_keeps_its_input() {
        let mut cfg = old_default_file();
        cfg.extra_channels.insert("kg50".into(), calibrated(500.0));
        cfg.extra_channels.insert("ch1".into(), calibrated(9000.0));
        sync_extra_channels_into_legacy(&mut cfg);
        assert_eq!(
            migrate_input_defaults(&mut cfg),
            InputDefaultsMigration::default()
        );
        assert_eq!(cfg.kg50_input, Kg50Input::Amp2);
        assert_eq!(cfg.kg1000_input, Kg1000Input::Amp1);
        assert_eq!(cfg.extra_channels["kg50"].linear.m, Some(500.0));
        assert_eq!(cfg.extra_channels["ch1"].linear.m, Some(9000.0));
        assert_eq!(cfg.input_defaults_revision, INPUT_DEFAULTS_REVISION);
    }

    #[test]
    fn thermal_noise_or_captures_count_as_a_calibration() {
        for sensor in ["KG50", "KG1000"] {
            let mut cfg = old_default_file();
            cfg.temperature_captures.insert(
                sensor.into(),
                vec![TemperatureCapture {
                    expected: 0.0,
                    raw: 0.01,
                    temperature_c: Some(20.0),
                }],
            );
            let moved = migrate_input_defaults(&mut cfg);
            assert_eq!(moved.kg50_moved, sensor != "KG50");
            assert_eq!(moved.kg1000_moved, sensor != "KG1000");
        }
    }

    #[test]
    fn an_explicit_old_input_is_kept() {
        // Switched to AMP2 from P6: the P6 profile was saved.
        let mut cfg = old_default_file();
        cfg.kg50_input_profiles
            .insert("p6_differential".into(), Kg50InputProfile::default());
        // AMP1 selected through the route: it stamped the selection.
        cfg.kg1000_input_stamp_ms = 5_000;
        assert_eq!(
            migrate_input_defaults(&mut cfg),
            InputDefaultsMigration::default()
        );
        assert_eq!(cfg.kg50_input, Kg50Input::Amp2);
        assert_eq!(cfg.kg1000_input, Kg1000Input::Amp1);
        // A P5 profile saved by an earlier switch also proves a choice.
        let mut cfg = old_default_file();
        cfg.kg1000_profiles
            .insert("p5_differential".into(), Kg50InputProfile::default());
        assert!(!migrate_input_defaults(&mut cfg).kg1000_moved);
    }

    #[test]
    fn a_current_file_is_never_migrated_again() {
        let mut cfg = old_default_file();
        cfg.input_defaults_revision = INPUT_DEFAULTS_REVISION;
        assert_eq!(
            migrate_input_defaults(&mut cfg),
            InputDefaultsMigration::default()
        );
        assert_eq!(cfg.kg50_input, Kg50Input::Amp2);
        assert_eq!(cfg.kg1000_input, Kg1000Input::Amp1);
    }

    #[test]
    fn already_on_the_new_inputs_is_unchanged() {
        let mut cfg = old_default_file();
        switch_kg50_input(&mut cfg, Kg50Input::P6Differential);
        switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
        let before = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            migrate_input_defaults(&mut cfg),
            InputDefaultsMigration::default()
        );
        let mut after = serde_json::to_value(&cfg).unwrap();
        after["input_defaults_revision"] = before["input_defaults_revision"].clone();
        assert_eq!(after, before);
    }

    #[test]
    fn loading_migrates_once_and_saves_the_result() {
        let dir = std::env::temp_dir().join(format!("gs-input-defaults-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loadcell_calibration.json");
        let mut old = serde_json::to_value(old_default_file()).unwrap();
        old.as_object_mut()
            .unwrap()
            .remove("input_defaults_revision");
        std::fs::write(&path, old.to_string()).unwrap();
        let loaded = load_or_default_at(&path, false);
        assert_eq!(loaded.kg50_input, Kg50Input::P6Differential);
        assert_eq!(loaded.kg1000_input, Kg1000Input::P5Differential);
        // A person then picks AMP2 again: the next load keeps it.
        let mut chosen = loaded.clone();
        switch_kg50_input(&mut chosen, Kg50Input::Amp2);
        chosen.kg50_input_profiles.clear();
        save_at(&chosen, &path).unwrap();
        let reloaded = load_or_default_at(&path, false);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(reloaded.kg50_input, Kg50Input::Amp2);
        assert_eq!(reloaded.input_defaults_revision, INPUT_DEFAULTS_REVISION);
    }

    #[test]
    fn the_field_calibration_keeps_its_inputs() {
        // Fire 2026-11-17: KG50 chosen as P6, KG1000 calibrated on AMP1
        // before the 1000 kg selector existed.
        let raw =
            include_str!("../test-fixtures/loadcell-volts/fire-2026-11-17-calibration-v1.json");
        let mut cfg: LoadcellCalibrationFile = serde_json::from_str(raw).unwrap();
        migrate_calibration(&mut cfg);
        normalize_calibration(&mut cfg);
        let moved = migrate_input_defaults(&mut cfg);
        assert_eq!(moved, InputDefaultsMigration::default());
        assert_eq!(cfg.kg50_input, Kg50Input::P6Differential);
        assert_eq!(cfg.kg1000_input, Kg1000Input::Amp1);
        assert!(cfg.extra_channels["ch1"].linear.m.is_some_and(|m| m > 1.0));
    }
}
