//! Rail limits, calibration updates, guarded saves and calibration points.

use super::*;

/// MCP3564R full scale at unity gain: +/-2^23 codes is +/-VREF, so the
/// amplified KG1000/AMP2 KG50 inputs clip at the station's MCP3564R reference
/// (`LoadcellCalibrationFile::mcp_vref_v`, nominal 2.4 V), and the P6
/// differential input (PGA 16) at VREF / 16. The DAQ scales its codes by that
/// same setting, so the top rail is the full-scale code (2^23) at any
/// physical reference: with the reference measured at 2.2 V and the setting
/// 2.2 V, the rail is 2.2 V. None of this depends on the DAC P10 output gain.
/// In the 2026-11-16 test fire the KG1000 input sat at code 0xB40000
/// (3.375 V nominal, legacy raw 0.19427338, published as 1726 kg), past this.
/// KG1000 amplifier output floor. This analog limit cannot be derived from the
/// ADC: the test fire showed the amplifier stuck at legacy raw 0.0012-0.0021
/// (zero load is about raw 0.0120), which converted to -95 to -105 kg. The
/// floor was set at legacy raw 0.0025; in ADC-pin volts that is 0.0025 * k
/// (k = 16000/921), about 0.0434 V.
pub(super) const KG1000_LOW_RAIL_V: f32 = (0.0025 * LEGACY_RAW_TO_VOLTS) as f32;
/// ADC-pin volt limits outside of which a DAQ load-cell input is clipped, for
/// the sensor, the MCP3564R reference `vref` and (for KG50) the selected
/// input. `None` for other sensors.
pub fn loadcell_rail_limits_at(
    vref: f32,
    kg50_input: Kg50Input,
    sensor: &str,
) -> Option<(f32, f32)> {
    let unity = mcp_reference::unity_full_scale_v(vref);
    let p6 = mcp_reference::p6_full_scale_v(vref);
    match (sensor, kg50_input) {
        ("KG1000" | "ch1", _) => Some((KG1000_LOW_RAIL_V, unity)),
        ("KG50" | "kg50", Kg50Input::P6Differential) => Some((-p6, p6)),
        ("KG50" | "kg50", Kg50Input::Amp2) => Some((-unity, unity)),
        _ => None,
    }
}
/// Rail limits under `cfg`'s reference and selected inputs. P5 (1000 kg) is
/// the x4 differential scan: ±VREF/4, no amplifier floor.
pub fn loadcell_rail_limits_for(cfg: &LoadcellCalibrationFile, sensor: &str) -> Option<(f32, f32)> {
    if cfg.kg1000_input == Kg1000Input::P5Differential && matches!(sensor, "KG1000" | "ch1") {
        let p5 = mcp_reference::p5_full_scale_v(cfg.mcp_vref_v);
        return Some((-p5, p5));
    }
    loadcell_rail_limits_at(cfg.mcp_vref_v, cfg.kg50_input, sensor)
}
/// Rail limits at the nominal 2.4 V reference. Prefer `loadcell_rail_limits_for`.
#[cfg(test)]
pub fn loadcell_rail_limits(kg50_input: Kg50Input, sensor: &str) -> Option<(f32, f32)> {
    loadcell_rail_limits_at(mcp_reference::NOMINAL_MCP_VREF_V, kg50_input, sensor)
}
pub(super) fn volts_outside(limits: Option<(f32, f32)>, volts: f32) -> bool {
    limits.is_some_and(|(low, high)| !volts.is_finite() || volts <= low || volts >= high)
}
/// True when `volts` from a DAQ load cell is at an ADC or amplifier rail under
/// `cfg`'s reference and input, so a converted weight would be meaningless.
pub fn loadcell_volts_at_rail_for(cfg: &LoadcellCalibrationFile, sensor: &str, volts: f32) -> bool {
    volts_outside(loadcell_rail_limits_for(cfg, sensor), volts)
}
/// `loadcell_volts_at_rail_for` at the nominal 2.4 V reference.
#[cfg(test)]
pub fn loadcell_volts_at_rail(kg50_input: Kg50Input, sensor: &str, volts: f32) -> bool {
    volts_outside(loadcell_rail_limits(kg50_input, sensor), volts)
}
/// DAQ rails describe the real ADC scale: the DAQ (on hardware, or its real
/// firmware under FirmwareSimulator) publishes MCP3564R ADC-pin volts. The
/// station's own flight model publishes the load-cell input directly in kg
/// (zero load reads about 0 "V", a full tank about 8): both testing mode's
/// simulator (`flight_sim::sim_mode_enabled`) and FlightSim execution mode.
/// The volt rails do not apply to those kg samples.
pub fn daq_rails_apply() -> bool {
    !crate::flight_sim_runtime::enabled() && !crate::flight_sim::sim_mode_enabled()
}
/// Reject a calibration whose points or zero were captured on a clipped input.
pub(super) fn reject_railed_points(
    cfg: &LoadcellCalibrationFile,
    channel: &str,
    sensor: &str,
) -> Result<(), String> {
    let Some(entry) = cfg
        .extra_channels
        .get(channel)
        .filter(|_| daq_rails_apply())
    else {
        return Ok(());
    };
    let railed = |volts: f32| loadcell_volts_at_rail_for(cfg, sensor, volts);
    if let Some(zero) = entry.zero_raw.filter(|volts| railed(*volts)) {
        return Err(format!(
            "{sensor} zero {zero} V is at the ADC/amplifier rail; recapture it with the input in range"
        ));
    }
    if let Some(point) = entry.points.iter().find(|point| railed(point.raw)) {
        return Err(format!(
            "{sensor} point {} kg has {} V at the ADC/amplifier rail; recapture it with the input in range",
            point.expected, point.raw
        ));
    }
    Ok(())
}
/// Keep only temperature captures that still belong to a saved point or zero.
pub(super) fn retain_matching_captures(
    captures: &mut Vec<TemperatureCapture>,
    channel: Option<&GenericCalibrationChannel>,
) {
    let Some(channel) = channel else {
        captures.clear();
        return;
    };
    captures.retain(|capture| {
        (capture.expected.abs() <= 1e-6 && channel.zero_raw.is_some())
            || channel
                .points
                .iter()
                .any(|point| (point.expected - capture.expected).abs() < 1e-6)
    });
}
/// A UI save is explicitly scoped to one calibration channel. Everything else
/// comes from the authoritative current file, never the client's cached copy.
#[derive(Debug, Deserialize)]
pub struct CalibrationUpdate {
    pub channel: String,
    pub calibration: LoadcellCalibrationFile,
    /// `LoadcellCalibrationFile::revision` of the document the editor loaded
    /// and edited. Required: a save without it is refused (428), a save whose
    /// revision is not the station's current one is refused as stale (409).
    #[serde(default)]
    pub revision: Option<u64>,
    /// MCP3564R reference (V) the saved KG1000/KG50 points, zero, fit and
    /// thermal correction were captured and fitted at: the `mcp_vref_v` of the
    /// document the editor loaded. Required for `ch1` and `kg50` (422 when
    /// missing); a value that is not the station's current reference is
    /// refused (409), never converted or restamped. Per-channel
    /// `fitted_mcp_vref_v` inside `calibration` is ignored: a missing one
    /// deserializes as the legacy nominal and cannot be told from a real one.
    #[serde(default)]
    pub fitted_mcp_vref_v: Option<f32>,
}
#[cfg(test)]
impl CalibrationUpdate {
    /// An editor save of `channel` made against `base` as loaded.
    pub(crate) fn based_on(
        base: &LoadcellCalibrationFile,
        channel: &str,
        calibration: LoadcellCalibrationFile,
    ) -> Self {
        Self {
            channel: channel.into(),
            calibration,
            revision: Some(base.revision),
            fitted_mcp_vref_v: Some(base.mcp_vref_v),
        }
    }
}
/// Why a calibration write was refused; the web layer maps each to a status.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateRefusal {
    /// 428: the write does not say which revision it was based on.
    RevisionRequired(String),
    /// 409: the station's calibration (revision, 50 kg input or reference)
    /// changed since the client loaded it.
    Stale(String),
    /// 422: the write does not say which MCP3564R reference its volts are in.
    ReferenceRequired(String),
    /// 409: the update itself is not acceptable (unknown channel, legacy
    /// scale, railed points, invalid thermal or noise values).
    Rejected(String),
}
impl UpdateRefusal {
    pub fn message(&self) -> &str {
        match self {
            Self::RevisionRequired(m)
            | Self::Stale(m)
            | Self::ReferenceRequired(m)
            | Self::Rejected(m) => m,
        }
    }
}
impl std::fmt::Display for UpdateRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
/// DAQ inputs whose volts are scaled by the MCP3564R reference: the load
/// cells and the chamber PT (CH6, connector volts = ADC volts x 11).
pub fn uses_mcp_reference(sensor_or_channel: &str) -> bool {
    matches!(
        sensor_or_channel,
        "ch1" | "kg50" | "KG1000" | "KG50" | CHAMBER_CHANNEL | CHAMBER_SENSOR
    )
}
/// Check that a write was made against the station's current calibration.
/// `revision` is the revision the client loaded; `vref` the reference its
/// readings were taken under, required when `needs_reference`. Messages tell
/// the operator what changed and to reload.
pub fn check_base(
    current: &LoadcellCalibrationFile,
    revision: Option<u64>,
    vref: Option<f32>,
    needs_reference: bool,
) -> Result<(), UpdateRefusal> {
    let Some(revision) = revision else {
        return Err(UpdateRefusal::RevisionRequired(
            "This client did not say which calibration revision it edited. Reload the calibration (update the UI if this repeats) and re-apply your changes.".into(),
        ));
    };
    if revision != current.revision {
        return Err(UpdateRefusal::Stale(format!(
            "Calibration changed on the station since it was loaded (loaded revision {revision}, station revision {}). Nothing was saved: reload the calibration and re-apply your changes.",
            current.revision
        )));
    }
    if needs_reference {
        let Some(vref) = vref else {
            return Err(UpdateRefusal::ReferenceRequired(
                "This save does not say which DAQ MCP3564R reference its readings were taken at, so it cannot be stored. Reload the calibration and re-apply your changes.".into(),
            ));
        };
        if vref != current.mcp_vref_v {
            return Err(UpdateRefusal::Stale(format!(
                "These readings were taken at DAQ MCP3564R reference {vref} V but the station reference is now {} V. Nothing was saved: reload the calibration and capture the points again.",
                current.mcp_vref_v
            )));
        }
    }
    Ok(())
}
pub fn merge_channel_update(
    current: &LoadcellCalibrationFile,
    update: &CalibrationUpdate,
) -> Result<LoadcellCalibrationFile, UpdateRefusal> {
    let channel = update.channel.as_str();
    let sensor = match channel {
        "ch1" => "KG1000",
        "kg50" => "KG50",
        "iadc" => "IADC",
        // The combustion chamber PT: psi = f(DAQ chamber connector volts).
        CHAMBER_CHANNEL => CHAMBER_SENSOR,
        _ => {
            return Err(UpdateRefusal::Rejected(
                "Unknown calibration channel".into(),
            ));
        }
    };
    if update.calibration.version < CALIBRATION_VERSION {
        return Err(UpdateRefusal::Rejected(format!(
            "Calibration version {} uses the legacy raw scale; reload calibration (version {CALIBRATION_VERSION}, volts) before saving",
            update.calibration.version
        )));
    }
    check_base(
        current,
        update.revision,
        update.fitted_mcp_vref_v,
        uses_mcp_reference(channel),
    )?;
    if channel == "kg50" && update.calibration.kg50_input != current.kg50_input {
        return Err(UpdateRefusal::Stale(
            "50 kg input changed; reload calibration before saving".into(),
        ));
    }
    if channel == "ch1" && update.calibration.kg1000_input != current.kg1000_input {
        return Err(UpdateRefusal::Stale(
            "1000 kg input changed; reload calibration before saving".into(),
        ));
    }
    // Provenance: the reference the client says it fitted at (checked equal
    // to the station's above), never a value filled in here. Other channels
    // do not carry one.
    let fitted = if uses_mcp_reference(channel) {
        update.fitted_mcp_vref_v
    } else {
        None
    };
    let incoming = &update.calibration;
    let mut result = current.clone();
    // An omitted selected channel means an explicit reset. Keep an empty entry
    // so normalization cannot resurrect its old legacy slope, zero or points.
    result.extra_channels.insert(
        channel.into(),
        incoming
            .extra_channels
            .get(channel)
            .cloned()
            .unwrap_or_default(),
    );
    if let Some(entry) = result.extra_channels.get_mut(channel) {
        entry.fitted_mcp_vref_v = fitted;
        stamp_from(current.extra_channels.get(channel), entry);
    }
    result.thermal.remove(sensor);
    if let Some(value) = incoming.thermal.get(sensor) {
        let mut value = value.clone();
        value.fitted_mcp_vref_v = fitted;
        result.thermal.insert(sensor.into(), value);
    }
    result.noise.remove(sensor);
    if let Some(value) = incoming.noise.get(sensor) {
        result.noise.insert(sensor.into(), value.clone());
    }
    result.temperature_captures.remove(sensor);
    if let Some(value) = incoming.temperature_captures.get(sensor) {
        let mut captures = value.clone();
        retain_matching_captures(&mut captures, result.extra_channels.get(channel));
        if !captures.is_empty() {
            result.temperature_captures.insert(sensor.into(), captures);
        }
    }
    reject_railed_points(&result, channel, sensor).map_err(UpdateRefusal::Rejected)?;
    // Make the selected authoritative generic channel agree with legacy fields
    // before migration normalization (including explicit zero/fit removal).
    sync_extra_channels_into_legacy(&mut result);
    normalize_calibration(&mut result);
    validate_thermal(&result).map_err(UpdateRefusal::Rejected)?;
    Ok(result)
}
/// Persist a change to the station's calibration as a new revision: `cfg`
/// leaves with its revision advanced past the one it was built from (and
/// unchanged when the write fails). Every runtime writer goes through this or
/// `save_guarded`, so every write moves the revision clients edit against.
pub fn save(cfg: &mut LoadcellCalibrationFile) -> Result<(), String> {
    let previous = next_revision(cfg);
    save_at(cfg, &calibration_path()).inspect_err(|_| cfg.revision = previous)
}
/// Advance `cfg.revision`, returning the previous one.
pub(super) fn next_revision(cfg: &mut LoadcellCalibrationFile) -> u64 {
    let previous = cfg.revision;
    cfg.revision = previous.wrapping_add(1);
    previous
}
#[derive(Debug)]
pub(crate) enum GuardedSaveOutcome {
    Durable,
    /// Rename completed; a failed directory sync makes crash durability unknown.
    PublishedUncertain(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveBoundary {
    Prepare,
    Unchanged,
    Replace,
}
pub(crate) fn save_at(cfg: &LoadcellCalibrationFile, path: &std::path::Path) -> Result<(), String> {
    match save_at_checked(cfg, path, false, |_| Ok(()))? {
        GuardedSaveOutcome::Durable => Ok(()),
        GuardedSaveOutcome::PublishedUncertain(error) => Err(error),
    }
}
/// Calibration format/backups remain identical. Only this guarded path owns
/// a unique create_new temporary, so a refusal cannot remove another writer's
/// historical fixed json.tmp file. No SDK/DISPATCH/Stop/GSE guard is involved.
/// Like `save`, a new revision; a published but uncertain write keeps it.
pub(crate) fn save_guarded(
    cfg: &mut LoadcellCalibrationFile,
    guard: impl FnMut(SaveBoundary) -> Result<(), String>,
) -> Result<GuardedSaveOutcome, String> {
    let previous = next_revision(cfg);
    save_at_checked(cfg, &calibration_path(), true, guard).inspect_err(|_| cfg.revision = previous)
}
#[cfg(test)]
pub(super) type GuardedReplaceTestHook = (std::path::PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
pub(super) static GUARDED_REPLACE_TEST_HOOK: std::sync::Mutex<Option<GuardedReplaceTestHook>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) fn set_guarded_replace_test_hook(
    path: std::path::PathBuf,
    hook: impl FnOnce() + Send + 'static,
) {
    *GUARDED_REPLACE_TEST_HOOK.lock().unwrap() = Some((path, Box::new(hook)));
}
#[cfg(test)]
pub(super) fn guarded_replace_test_hook(path: &std::path::Path) {
    let mut slot = GUARDED_REPLACE_TEST_HOOK.lock().unwrap();
    let hook = if slot.as_ref().is_some_and(|(owner, _)| owner == path) {
        slot.take().map(|(_, hook)| hook)
    } else {
        None
    };
    drop(slot);
    if let Some(hook) = hook {
        hook();
    }
}
pub(super) struct OwnedCalibrationTemporary {
    pub(super) path: std::path::PathBuf,
    pub(super) remove_on_drop: bool,
}
impl Drop for OwnedCalibrationTemporary {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
/// The local calibration file alone retains private source annotations. All
/// network and recording outputs use the ordinary public serialization.
#[derive(Serialize)]
struct CalibrationOnDisk<'a> {
    #[serde(flatten)]
    calibration: &'a LoadcellCalibrationFile,
    #[serde(skip_serializing_if = "Option::is_none")]
    kg1000_input_profiles: Option<&'a serde_json::value::RawValue>,
}

pub(super) fn save_at_checked(
    cfg: &LoadcellCalibrationFile,
    path: &std::path::Path,
    unique_temporary: bool,
    mut guard: impl FnMut(SaveBoundary) -> Result<(), String>,
) -> Result<GuardedSaveOutcome, String> {
    use std::io::Write;
    guard(SaveBoundary::Prepare)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all({parent:?}): {e}"))?;
    let disk = CalibrationOnDisk {
        calibration: cfg,
        kg1000_input_profiles: cfg
            .kg1000_input_profiles
            .as_ref()
            .map(|archive| archive.0.as_ref()),
    };
    let raw =
        serde_json::to_string_pretty(&disk).map_err(|e| format!("serialize calibration: {e}"))?;
    if let Ok(previous) = std::fs::read(path) {
        if previous == raw.as_bytes() {
            guard(SaveBoundary::Unchanged)?;
            if unique_temporary {
                // A previous replaced-but-uncertain write is not made durable
                // merely by reading identical bytes on this attempt.
                confirm_existing_calibration_durability(path, parent, raw.as_bytes())?;
                guard(SaveBoundary::Unchanged)?;
            }
            return Ok(GuardedSaveOutcome::Durable);
        }
        let backups = path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("calibration_backups");
        std::fs::create_dir_all(&backups)
            .map_err(|e| format!("create calibration backups: {e}"))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let backup = backups.join(format!(
            "{}-{stamp}.json",
            path.file_stem().unwrap_or_default().to_string_lossy()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
            .map_err(|e| format!("create calibration backup: {e}"))?;
        file.write_all(&previous)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("save calibration backup: {e}"))?;
        #[cfg(unix)]
        std::fs::File::open(&backups)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("sync calibration backups: {e}"))?;
    }
    let temporary_path = if unique_temporary {
        path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            rand::random::<u128>()
        ))
    } else {
        path.with_extension("json.tmp")
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if unique_temporary {
        options.create_new(true);
    } else {
        options.create(true).truncate(true);
    }
    let mut file = options
        .open(&temporary_path)
        .map_err(|e| format!("open calibration temporary file: {e}"))?;
    let mut temporary = OwnedCalibrationTemporary {
        path: temporary_path,
        remove_on_drop: unique_temporary,
    };
    let written = file
        .write_all(raw.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write calibration {path:?}: {e}"));
    drop(file);
    written?;
    // The only publication boundary. An expired original guard drops only
    // this successfully create_new-owned temporary; prior tare stays intact.
    #[cfg(test)]
    guarded_replace_test_hook(path);
    guard(SaveBoundary::Replace)?;
    std::fs::rename(&temporary.path, path)
        .map_err(|e| format!("replace calibration {path:?}: {e}"))?;
    temporary.remove_on_drop = false;
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        return Ok(GuardedSaveOutcome::PublishedUncertain(format!(
            "calibration file replaced but directory sync failed; persistence is uncertain: {error}"
        )));
    }
    Ok(GuardedSaveOutcome::Durable)
}
pub(super) fn confirm_existing_calibration_durability(
    path: &std::path::Path,
    parent: &std::path::Path,
    expected: &[u8],
) -> Result<(), String> {
    use std::io::Read;
    let uncertain = |error| format!("matching calibration durability remains uncertain: {error}");
    let mut file = std::fs::File::open(path).map_err(uncertain)?;
    let mut observed = Vec::new();
    file.read_to_end(&mut observed).map_err(uncertain)?;
    if observed != expected {
        return Err("calibration contents changed during durability verification".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = file.metadata().map_err(uncertain)?;
        let same_path = |current: &std::fs::Metadata| {
            current.dev() == identity.dev() && current.ino() == identity.ino()
        };
        if !same_path(&std::fs::metadata(path).map_err(uncertain)?) {
            return Err("calibration owner changed during durability verification".into());
        }
        file.sync_all().map_err(uncertain)?;
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(uncertain)?;
        if !same_path(&std::fs::metadata(path).map_err(uncertain)?) {
            return Err("calibration owner changed after durability verification".into());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Err("matching calibration durability remains uncertain: file/path identity verification is unavailable".into())
    }
}
/// The points a refit uses: each in the current zero's reference
/// (`mapped_raw`), plus the zero as a 0 point.
pub(super) fn points_for_channel(
    cfg: &LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> Vec<(f64, f64)> {
    match channel {
        CalibrationChannel::Custom(key) => cfg
            .extra_channels
            .get(key)
            .map(|channel| {
                let mut points: Vec<(f64, f64)> = channel
                    .points
                    .iter()
                    .map(|p| (mapped_raw(channel, p) as f64, p.expected as f64))
                    .collect();
                if let Some(zero_raw) = channel.zero_raw {
                    points.push((zero_raw as f64, 0.0));
                }
                points
            })
            .unwrap_or_default(),
    }
}
pub(super) fn channel_linear_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut ChannelLinear {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().linear
        }
    }
}
pub(super) fn zero_raw_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut Option<f32> {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().zero_raw
        }
    }
}
pub(super) fn fit_meta_mut<'a>(
    cfg: &'a mut LoadcellCalibrationFile,
    channel: &CalibrationChannel,
) -> &'a mut Option<FitMeta> {
    match channel {
        CalibrationChannel::Custom(key) => {
            &mut cfg.extra_channels.entry(key.clone()).or_default().fit
        }
    }
}
pub(super) fn update_weights_kg(cfg: &mut LoadcellCalibrationFile) {
    let mut values: Vec<f32> = cfg
        .points_ch1
        .iter()
        .map(|p| p.kg)
        .chain(cfg.points_iadc.iter().map(|p| p.expected))
        .chain(
            cfg.extra_channels
                .values()
                .flat_map(|channel| channel.points.iter().map(|p| p.expected)),
        )
        .filter(|v| v.is_finite())
        .collect();
    values.sort_by(f32::total_cmp);
    values.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    cfg.weights_kg = values;
}
pub fn upsert_point(
    cfg: &mut LoadcellCalibrationFile,
    channel: CalibrationChannel,
    expected: f32,
    raw: f32,
) {
    match &channel {
        CalibrationChannel::Custom(key) => {
            let channel = cfg.extra_channels.entry(key.clone()).or_default();
            // The points already there keep their reference; the new one is
            // relative to the zero it is captured against.
            stamp_points(channel);
            let zero_raw_ref = channel.zero_raw;
            if let Some(p) = channel
                .points
                .iter_mut()
                .find(|p| (p.expected - expected).abs() < 1e-6)
            {
                p.raw = raw;
                p.zero_raw_ref = zero_raw_ref;
            } else {
                channel.points.push(CalibrationPoint {
                    expected,
                    raw,
                    zero_raw_ref,
                    ..Default::default()
                });
            }
        }
    }
    sync_extra_channels_into_legacy(cfg);
    update_weights_kg(cfg);
}
pub fn capture_zero(cfg: &mut LoadcellCalibrationFile, sensor_id: &str, raw: f32) {
    let channel = CalibrationChannel::from_str(sensor_id);
    *zero_raw_mut(cfg, &channel) = Some(raw);
    // A zero captured for a calibration is part of it, not a re-zero.
    let CalibrationChannel::Custom(key) = &channel;
    if let Some(entry) = cfg.extra_channels.get_mut(key) {
        entry.zero_changed_ms = None;
    }
    sync_extra_channels_into_legacy(cfg);
}
/// Set (or, with `None`, remove) only `channel`'s zero: points, fit, span
/// and reference stamp are kept, so the curve shifts and keeps its shape
/// (calibration re-zero, `calibration_rezero`); `changed_ms` dates it
/// (`zero_changed_ms`). The points keep the zero they were captured against
/// (`zero_raw_ref`), so a refit maps them to the new zero. The legacy mirror
/// follows.
pub fn set_zero(
    cfg: &mut LoadcellCalibrationFile,
    channel: &str,
    zero_raw: Option<f32>,
    changed_ms: i64,
) {
    let channel = CalibrationChannel::from_str(channel);
    *zero_raw_mut(cfg, &channel) = zero_raw;
    let CalibrationChannel::Custom(key) = &channel;
    if let Some(entry) = cfg.extra_channels.get_mut(key) {
        entry.zero_changed_ms = Some(changed_ms);
    }
    sync_extra_channels_into_legacy(cfg);
}
pub fn capture_span(cfg: &mut LoadcellCalibrationFile, sensor_id: &str, raw: f32, known_kg: f32) {
    let channel = CalibrationChannel::from_str(sensor_id);
    upsert_point(cfg, channel.clone(), known_kg, raw);
    let mode = if zero_raw(&channel, cfg).is_some() {
        FitMode::LinearZero
    } else {
        FitMode::Linear
    };
    let _ = refit_channel(cfg, channel, mode);
}
pub(super) fn zero_raw(channel: &CalibrationChannel, cfg: &LoadcellCalibrationFile) -> Option<f32> {
    match channel {
        CalibrationChannel::Custom(key) => cfg.extra_channels.get(key).and_then(|c| c.zero_raw),
    }
}
