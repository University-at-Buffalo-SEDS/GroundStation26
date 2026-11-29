use super::*;
struct Directory(std::path::PathBuf);
impl Directory {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("gs-guarded-calibration-{}", rand::random::<u128>()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn owned_temporary_count(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("loadcell.json.tmp.")
        })
        .count()
}
#[test]
fn late_replace_guard_preserves_previous_tare_and_never_removes_unowned_fixed_temporary() {
    let directory = Directory::new();
    let path = directory.0.join("loadcell.json");
    let original = LoadcellCalibrationFile::default();
    save_at(&original, &path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let fixed = path.with_extension("json.tmp");
    std::fs::write(&fixed, b"another writer owns this").unwrap();
    let mut changed = original.clone();
    changed.ch1_zero_raw = Some(0.123);
    let mut boundaries = Vec::new();
    let result = save_at_checked(&changed, &path, true, |boundary| {
        boundaries.push(boundary);
        if boundary == SaveBoundary::Replace {
            Err("original capture expired".into())
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    assert_eq!(boundaries, [SaveBoundary::Prepare, SaveBoundary::Replace]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&fixed).unwrap(), b"another writer owns this");
    assert_eq!(owned_temporary_count(&directory.0), 0);
}
#[test]
fn identical_data_shortcut_still_requires_original_current_guard() {
    let directory = Directory::new();
    let path = directory.0.join("loadcell.json");
    let original = LoadcellCalibrationFile::default();
    save_at(&original, &path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let result = save_at_checked(&original, &path, true, |boundary| {
        if boundary == SaveBoundary::Unchanged {
            Err("original capture expired".into())
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(owned_temporary_count(&directory.0), 0);
}
#[test]
fn matching_bytes_do_not_claim_durable_when_the_owned_path_disappears_after_read() {
    let directory = Directory::new();
    let path = directory.0.join("loadcell.json");
    let original = LoadcellCalibrationFile::default();
    save_at(&original, &path).unwrap();
    let mut removed = false;
    let result = save_at_checked(&original, &path, true, |boundary| {
        if boundary == SaveBoundary::Unchanged && !removed {
            std::fs::remove_file(&path).unwrap();
            removed = true;
        }
        Ok(())
    });
    assert!(
        result.is_err(),
        "a previous matching read is not current file/directory durability proof"
    );
    assert!(removed && !path.exists());
    assert_eq!(owned_temporary_count(&directory.0), 0);
}
#[test]
fn guarded_success_keeps_normal_json_and_backup_format_without_consuming_fixed_temporary() {
    let directory = Directory::new();
    let path = directory.0.join("loadcell.json");
    let original = LoadcellCalibrationFile::default();
    save_at(&original, &path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let fixed = path.with_extension("json.tmp");
    std::fs::write(&fixed, b"keep").unwrap();
    let mut changed = original.clone();
    changed.ch1_zero_raw = Some(0.123);
    assert!(matches!(
        save_at_checked(&changed, &path, true, |_| Ok(())).unwrap(),
        GuardedSaveOutcome::Durable
    ));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        serde_json::to_string_pretty(&changed).unwrap().as_bytes()
    );
    assert_eq!(std::fs::read(&fixed).unwrap(), b"keep");
    let backups = std::fs::read_dir(directory.0.join("calibration_backups"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read(backups[0].path()).unwrap(), before);
    assert_eq!(owned_temporary_count(&directory.0), 0);
}
