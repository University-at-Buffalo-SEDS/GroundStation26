//! Station parameters: values that describe the station's equipment and are
//! set ahead of time (the regulator set pressures, the nitrogen bottle
//! pressure). The station serves them as one generic list; the UI renders
//! whatever the list contains in Settings > Ground Station
//! (docs/backend/station-parameters.md).
//!
//! `GET /api/station/parameters` (ViewData): every parameter with its
//! definition (label, section, group, unit, type, range, default, help, who
//! may edit), its current value and whether this account may edit it.
//! `PUT /api/station/parameters` (SendCommands): `{expected_revision,
//! values: {id: number|null}}`; `null` returns a parameter to its default.
//! Every value is validated against its definition before anything is saved;
//! one bad value refuses the whole request. A change is persisted (atomic
//! write beside the station database), logged as a station message and kept
//! in the audit list (`GET /api/station/parameters/audit`).
//!
//! These parameters are display, simulation and warning inputs only: no
//! fill, vent, dump, abort or Launch decision reads them, so a change can
//! never delay or refuse a command. A fill or GSE pressure set point above
//! its regulator's set pressure is a warning (`supply_warnings`): served
//! with the list and posted on the station's warning channel.
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub mod supply_warnings;

pub const PATH: &str = "/api/station/parameters";
pub const AUDIT_PATH: &str = "/api/station/parameters/audit";
const FILE: &str = "station_parameters.json";
const FILE_VERSION: u32 = 1;
const AUDIT_LIMIT: usize = 200;
const MAX_BODY_BYTES: usize = 16 * 1024;

/// The value types a parameter may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Number,
    Integer,
}

/// Who may change a parameter, in the station's existing permission terms.
/// Every parameter so far is `send_commands`: operators who may send
/// commands, as for the fill targets and the GSE settings. A future
/// administrator-only parameter adds `admin` (the launch site's rule); the
/// UI already reads both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditPermission {
    SendCommands,
    /// Calibration access: edit (the Calibration page's own rule).
    CalibrationEdit,
}

impl EditPermission {
    fn allows(self, principal: &AuthPrincipal) -> bool {
        match self {
            Self::SendCommands => principal.permissions.allows(Permission::SendCommands),
            Self::CalibrationEdit => principal.calibration_access.edit,
        }
    }
    /// The same rule in the Settings access list's terms
    /// (crate::settings_access).
    pub fn needs(self) -> &'static [crate::settings_access::Need] {
        match self {
            Self::SendCommands => &[crate::settings_access::Need::SendCommands],
            Self::CalibrationEdit => &[crate::settings_access::Need::CalibrationEdit],
        }
    }
    fn refusal(self) -> &'static str {
        match self {
            Self::SendCommands => "command permission",
            Self::CalibrationEdit => "calibration edit access",
        }
    }
}

/// One parameter's definition. `section` names a Settings > Ground Station
/// section (`mission` is "Fill & launch"); `group` is the card it shares
/// with the other parameters of the same group.
#[derive(Clone, Copy, Debug)]
pub struct Definition {
    pub id: &'static str,
    pub label: &'static str,
    pub section: &'static str,
    pub group: &'static str,
    pub unit: &'static str,
    pub kind: Kind,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: f64,
    pub help: &'static str,
    pub edit: EditPermission,
    /// Whether the UI confirms a change first (crate::settings_access).
    pub confirm: crate::settings_access::Confirm,
    /// What a change affects (the confirmation dialog's text).
    pub affects: &'static str,
}

pub const N2_REGULATOR_SET_PSI: &str = "n2_regulator_set_psi";
pub const N2O_REGULATOR_SET_PSI: &str = "n2o_regulator_set_psi";
pub const N2_BOTTLE_PSI: &str = "n2_bottle_psi";
pub const FC_HEADING_REFERENCE_DEG: &str = "fc_heading_reference_deg";
pub const RECALIBRATE_OFFSET_KG: &str = "recalibrate_offset_kg";
pub const KG1000_RATED_KG: &str = "kg1000_rated_kg";
pub const HTFP_KG1000_RATED_KG: &str = "htfp_kg1000_rated_kg";
pub const KG1000_SPIKE_RATIO: &str = "kg1000_spike_ratio";
pub const KG1000_SPIKE_FLOOR_KG: &str = "kg1000_spike_floor_kg";
pub const FILL_DUMP_EMPTY_MASS_KG: &str = "fill_dump_empty_mass_kg";
pub const FILL_DUMP_EMPTY_PRESSURE_PSI: &str = "fill_dump_empty_pressure_psi";
pub const FILL_DUMP_EMPTY_HOLD_S: &str = "fill_dump_empty_hold_s";
pub const FILL_DUMP_FAULT_MASS_KG: &str = "fill_dump_fault_mass_kg";
pub const STREAM_VOICE_LEVELLING: &str = "stream_voice_levelling";
pub const STREAM_VOICE_LEVEL_DBFS: &str = "stream_voice_level_dbfs";
const STREAM_AUDIO_GROUP: &str = "Stream audio";
const SUPPLY_GROUP: &str = "Fill system supply";
const FILL_DUMP_GROUP: &str = "Fill and dump test";
const THRUST_CELL_GROUP: &str = "Thrust cell readings";
const RATED_HELP: &str = "The load this 1000 kg (thrust) cell is rated for, from its data sheet. The burn report keeps every reading of the cell up to this load as thrust. Above it the cell's reading is not trusted and is left out. When readings stay above it (at least 4 in a row, not pinned at one value) the report says how many, how high and that the impulse and peak are lower bounds; shorter bursts are spikes and a pinned value is a clamp. Readings at the ends of the converter's range are left out whatever this says.\n\nOnly the burn report and the motor review read it, also when a recording is calculated again. No reading, fill, vent, dump, abort or Launch decision uses it.";
const SPIKE_HELP: &str = "How the burn report tells a spike from a real change on the 1000 kg (thrust) cells. A reading is a spike, and is left out, when it lies further than the share times the load (at least times the floor) from the median of its 7 readings. A change that holds for 4 readings moves that median and is kept however fast it is; so only bursts of 1 to 3 readings that come back are dropped. The report says how many and when (flag kg1000_spikes).\n\nThe defaults come from the recorded fires: the stand's real ringing stayed within 0.43 of the load, the bad readings were 0.61 to 3.7 away. Raise the share if a stand rings harder. Only the burn report and the motor review read them, also when a recording is calculated again. No reading, fill, vent, dump, abort or Launch decision uses them.";
const FILL_DUMP_HELP: &str = "The full fill and dump test counts the tank as empty when the fill mass (against the fill's own tare) and the tank pressure stay at or below these values, with fresh readings, for the hold time. Stale or missing readings never count.\n\nOnly the test's result and the end of its recording use it: no valve is opened or closed by it, and Dump and Vent stay open when the test ends.";

/// Every parameter, in display order.
pub const DEFINITIONS: &[Definition] = &[
    Definition {
        id: N2_REGULATOR_SET_PSI,
        label: "N2 regulator set pressure",
        section: "mission",
        group: SUPPLY_GROUP,
        unit: "psi",
        kind: Kind::Number,
        min: 0.0,
        max: 3000.0,
        step: 5.0,
        default: 1000.0,
        help: "The outlet pressure the nitrogen bottle's regulator is set to. Set it to the regulator's dial before the operation.\n\nThe live diagram draws the regulator at this pressure (never above the N2 bottle pressure) and the station's software simulator pressurises the tank up to it. No fill, vent, dump or abort decision uses it.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "The N2 regulator pressure every user's live diagram and the station's simulator use.",
    },
    Definition {
        id: N2O_REGULATOR_SET_PSI,
        label: "N2O regulator set pressure",
        section: "mission",
        group: SUPPLY_GROUP,
        unit: "psi",
        kind: Kind::Number,
        min: 0.0,
        max: 1500.0,
        step: 5.0,
        default: 750.0,
        help: "The outlet pressure the nitrous bottle's regulator is set to. Set it to the regulator's dial before the operation.\n\nThe regulator cannot deliver more than the bottle's vapour pressure (about 745 psi at 20 °C), so a set pressure above that leaves the bottle pressure in charge. The live diagram draws the regulator at the lower of the two and the station's software simulator stops a nitrous fill at it. No fill, vent, dump or abort decision uses it.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "The N2O regulator pressure every user's live diagram, warnings and the station's simulator use.",
    },
    Definition {
        id: N2_BOTTLE_PSI,
        label: "N2 bottle pressure",
        section: "mission",
        group: SUPPLY_GROUP,
        unit: "psi",
        kind: Kind::Number,
        min: 0.0,
        max: 6000.0,
        step: 10.0,
        default: 2200.0,
        help: "The nitrogen bottle's pressure as read on its gauge when it is connected. The station does not measure it.\n\nThe live diagram shows it on the bottle and never draws the N2 regulator above it. No fill, vent, dump or abort decision uses it.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "The N2 bottle pressure every user's live diagram shows.",
    },
    Definition {
        id: FILL_DUMP_EMPTY_MASS_KG,
        label: "Empty: mass at or below",
        section: "mission",
        group: FILL_DUMP_GROUP,
        unit: "kg",
        kind: Kind::Number,
        min: 0.0,
        max: 1.0,
        step: 0.01,
        default: 0.10,
        help: FILL_DUMP_HELP,
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "When every user's fill and dump test counts the tank as empty.",
    },
    Definition {
        id: FILL_DUMP_EMPTY_PRESSURE_PSI,
        label: "Empty: tank pressure at or below",
        section: "mission",
        group: FILL_DUMP_GROUP,
        unit: "psi",
        kind: Kind::Number,
        min: 0.0,
        max: 50.0,
        step: 0.5,
        default: 5.0,
        help: FILL_DUMP_HELP,
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "When every user's fill and dump test counts the tank as empty.",
    },
    Definition {
        id: FILL_DUMP_EMPTY_HOLD_S,
        label: "Empty: held for",
        section: "mission",
        group: FILL_DUMP_GROUP,
        unit: "s",
        kind: Kind::Integer,
        min: 5.0,
        max: 120.0,
        step: 1.0,
        default: 10.0,
        help: FILL_DUMP_HELP,
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "When every user's fill and dump test counts the tank as empty.",
    },
    Definition {
        id: FILL_DUMP_FAULT_MASS_KG,
        label: "Sensor fault: mass below",
        section: "mission",
        group: FILL_DUMP_GROUP,
        unit: "kg",
        kind: Kind::Number,
        min: -5.0,
        max: 0.0,
        step: 0.1,
        default: -0.5,
        help: "A fill mass below this (against the fill's own tare) is a load-cell fault, never empty: the fill and dump test holds its state and shows the fault. Only the test's result uses it; no valve is opened or closed by it.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "When every user's fill and dump test reports a load-cell fault.",
    },
    Definition {
        id: STREAM_VOICE_LEVELLING,
        label: "Level crew voices in the stream",
        section: "network",
        group: STREAM_AUDIO_GROUP,
        unit: "",
        kind: Kind::Integer,
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 1.0,
        help: "On (1): the station brings every voice in the stream's audio (each crew member, the radio and each commentary microphone) to about the same loudness, so a quiet microphone and a loud one land at the same level, and keeps the voices together from clipping. Off (0): the stream carries each voice as its microphone sent it.\n\nOnly the stream's audio changes. The voice chat itself, its recording, commands and the vehicle are not affected (docs/backend/crew-voice.md, \"Stream voice levelling\").",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "How loud each voice is in the stream every viewer hears; the voice chat itself is unchanged.",
    },
    Definition {
        id: STREAM_VOICE_LEVEL_DBFS,
        label: "Stream voice level",
        section: "network",
        group: STREAM_AUDIO_GROUP,
        unit: "dBFS",
        kind: Kind::Number,
        min: -30.0,
        max: -12.0,
        step: 1.0,
        default: -20.0,
        help: "The loudness (short-term RMS, dB below full scale) each voice is brought to in the stream while levelling is on. Higher is louder; -20 suits speech next to camera sound.\n\nOnly the stream's audio uses it. The voice chat itself, its recording, commands and the vehicle are not affected.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "How loud the voices are in the stream every viewer hears; the voice chat itself is unchanged.",
    },
    Definition {
        id: FC_HEADING_REFERENCE_DEG,
        label: "FC heading reference",
        section: "flight",
        group: "Vehicle attitude",
        unit: "°",
        kind: Kind::Number,
        min: 0.0,
        max: 360.0,
        step: 1.0,
        default: 0.0,
        help: "The compass bearing (true, clockwise from north) the Flight Computer's +X axis faces when it calibrates on the pad. The FC has no magnetometer: it measures its attitude from that direction, so the station needs it to turn the FC's attitude into a compass heading.\n\nThe maps and the watches point the rocket by this heading (docs/vehicle-attitude.md). Display only: no fill, vent, dump, abort or Launch decision uses it.",
        edit: EditPermission::SendCommands,
        confirm: crate::settings_access::Confirm::Required,
        affects: "The rocket heading every user's maps and watches show.",
    },
    Definition {
        id: RECALIBRATE_OFFSET_KG,
        label: "Suggest recalibration above",
        section: "loadcells",
        group: "Calibration",
        unit: "kg",
        kind: Kind::Number,
        min: 0.1,
        max: 100.0,
        step: 0.1,
        default: 2.0,
        help: "How far a load cell's current zero may sit from its calibration fit before the Calibration page suggests recalibrating it. A re-zero moves the zero without refitting: the offset is what the fit reads at the current zero (on the page: re-zero offset).\n\nOnly the Calibration page reads it, as a suggestion. No reading, fill, vent, dump, abort or Launch decision uses it.",
        edit: EditPermission::CalibrationEdit,
        confirm: crate::settings_access::Confirm::Required,
        affects: "When every user's Calibration page suggests recalibrating a load cell.",
    },
    Definition {
        id: KG1000_RATED_KG,
        label: "DAQ 1000 kg cell rated load",
        section: "loadcells",
        group: THRUST_CELL_GROUP,
        unit: "kg",
        kind: Kind::Number,
        min: 100.0,
        max: 5000.0,
        step: 10.0,
        default: crate::burn_report::thrust::KG1000_RATED_DEFAULT_KG,
        help: RATED_HELP,
        edit: EditPermission::CalibrationEdit,
        confirm: crate::settings_access::Confirm::Required,
        affects: "Which readings of the DAQ's 1000 kg cell every burn report keeps as thrust.",
    },
    Definition {
        id: HTFP_KG1000_RATED_KG,
        label: "HTFP 1000 kg cell rated load",
        section: "loadcells",
        group: THRUST_CELL_GROUP,
        unit: "kg",
        kind: Kind::Number,
        min: 100.0,
        max: 5000.0,
        step: 10.0,
        default: crate::burn_report::thrust::KG1000_RATED_DEFAULT_KG,
        help: RATED_HELP,
        edit: EditPermission::CalibrationEdit,
        confirm: crate::settings_access::Confirm::Required,
        affects: "Which readings of the HTFP's 1000 kg cell every burn report keeps as thrust.",
    },
    Definition {
        id: KG1000_SPIKE_RATIO,
        label: "1000 kg cell spike share",
        section: "loadcells",
        group: THRUST_CELL_GROUP,
        unit: "",
        kind: Kind::Number,
        min: 0.1,
        max: 5.0,
        step: 0.05,
        default: crate::burn_report::thrust::SPIKE_RATIO_DEFAULT,
        help: SPIKE_HELP,
        edit: EditPermission::CalibrationEdit,
        confirm: crate::settings_access::Confirm::Required,
        affects: "Which short bursts of the 1000 kg cells' readings every burn report drops as spikes.",
    },
    Definition {
        id: KG1000_SPIKE_FLOOR_KG,
        label: "1000 kg cell spike floor",
        section: "loadcells",
        group: THRUST_CELL_GROUP,
        unit: "kg",
        kind: Kind::Number,
        min: 1.0,
        max: 500.0,
        step: 1.0,
        default: crate::burn_report::thrust::SPIKE_FLOOR_DEFAULT_KG,
        help: SPIKE_HELP,
        edit: EditPermission::CalibrationEdit,
        confirm: crate::settings_access::Confirm::Required,
        affects: "Which short bursts of the 1000 kg cells' readings near zero load every burn report drops as spikes.",
    },
];

pub fn definition(id: &str) -> Option<&'static Definition> {
    DEFINITIONS.iter().find(|d| d.id == id)
}

/// The effective value of every parameter (the configured value or the
/// default), by id.
#[derive(Clone, Debug, PartialEq)]
pub struct Values(BTreeMap<&'static str, f64>);

impl Default for Values {
    fn default() -> Self {
        Self(DEFINITIONS.iter().map(|d| (d.id, d.default)).collect())
    }
}

impl Values {
    pub fn get(&self, id: &str) -> f64 {
        self.0
            .get(id)
            .copied()
            .or_else(|| definition(id).map(|d| d.default))
            .unwrap_or(f64::NAN)
    }
    fn from_saved(saved: &BTreeMap<String, Saved>) -> Self {
        let mut values = Self::default();
        for (id, entry) in saved {
            if let Some(d) = definition(id) {
                values.0.insert(d.id, entry.value);
            }
        }
        values
    }
}

// The values the rest of the station reads (live diagrams, the software
// simulator), which have no AppState. Tests keep their own per thread so a
// test that saves a value never changes another test's simulation.
#[cfg(not(test))]
static PUBLISHED: std::sync::RwLock<Option<Values>> = std::sync::RwLock::new(None);
#[cfg(test)]
thread_local! {
    static PUBLISHED: std::cell::RefCell<Option<Values>> = const { std::cell::RefCell::new(None) };
}

fn publish(values: Values) {
    #[cfg(not(test))]
    {
        *PUBLISHED.write().unwrap_or_else(|e| e.into_inner()) = Some(values);
    }
    #[cfg(test)]
    PUBLISHED.with(|cell| *cell.borrow_mut() = Some(values));
}

/// The current values (the defaults until the station loads its saved file).
pub fn current() -> Values {
    #[cfg(not(test))]
    {
        PUBLISHED
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default()
    }
    #[cfg(test)]
    {
        PUBLISHED.with(|cell| cell.borrow().clone().unwrap_or_default())
    }
}

/// One parameter's current value, read without copying the list (the
/// stream's audio path reads it for every frame and must not allocate).
pub fn value(id: &str) -> f64 {
    #[cfg(not(test))]
    {
        match PUBLISHED.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(values) => values.get(id),
            None => definition(id).map_or(f64::NAN, |d| d.default),
        }
    }
    #[cfg(test)]
    {
        PUBLISHED.with(|cell| match cell.borrow().as_ref() {
            Some(values) => values.get(id),
            None => definition(id).map_or(f64::NAN, |d| d.default),
        })
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    PUBLISHED.with(|cell| *cell.borrow_mut() = None);
}

/// Sets one value as if saved (tests of the code that reads it).
#[cfg(test)]
pub(crate) fn set_for_test(id: &'static str, value: f64) {
    let mut values = current();
    values.0.insert(id, value);
    publish(values);
}

/// A parameter with named values: an on/off switch (`boolean`, two
/// choices) or, past three options, a select (`choice`). The UI's settings
/// rule; plain numbers have none.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Choice {
    pub value: f64,
    pub label: &'static str,
}

fn control(id: &str) -> Option<(&'static str, &'static [Choice])> {
    const ON_OFF: &[Choice] = &[
        Choice {
            value: 1.0,
            label: "On",
        },
        Choice {
            value: 0.0,
            label: "Off",
        },
    ];
    (id == STREAM_VOICE_LEVELLING).then_some(("boolean", ON_OFF))
}

/// The N2 regulator's delivered pressure (psi): its set pressure, never above
/// the bottle.
pub fn n2_supply_psi(values: &Values) -> f64 {
    values
        .get(N2_REGULATOR_SET_PSI)
        .min(values.get(N2_BOTTLE_PSI))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Saved {
    value: f64,
    updated_at_ms: i64,
    updated_by: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at_ms: i64,
    pub by: String,
    pub id: String,
    pub label: String,
    /// The effective value before and after (a reset reads as the default).
    pub from: f64,
    pub to: f64,
    pub reset: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    revision: u64,
    #[serde(default)]
    values: BTreeMap<String, Saved>,
    #[serde(default)]
    audit: Vec<AuditEntry>,
}

#[derive(Default)]
struct Inner {
    file: File,
    data_dir: Option<PathBuf>,
}

#[derive(Default)]
pub struct Store {
    inner: Mutex<Inner>,
}

/// One parameter as served.
#[derive(Debug, Serialize)]
pub struct ParameterView {
    pub id: &'static str,
    pub label: &'static str,
    pub section: &'static str,
    pub group: &'static str,
    pub unit: &'static str,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: f64,
    pub value: f64,
    /// Whether a value is saved (false: the default applies).
    pub configured: bool,
    pub help: &'static str,
    pub edit_permission: EditPermission,
    /// Whether the requesting account may change it.
    pub editable: bool,
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<String>,
    /// `boolean` (an on/off switch) when the parameter has named values;
    /// absent for a plain number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<&'static str>,
    /// The named values (`control`), absent for a plain number.
    #[serde(skip_serializing_if = "<[Choice]>::is_empty")]
    pub choices: &'static [Choice],
}

#[derive(Debug, Serialize)]
pub struct ListView {
    pub version: u32,
    pub revision: u64,
    pub parameters: Vec<ParameterView>,
    /// Set points above their regulator (supply_warnings), filled in by the
    /// routes.
    pub warnings: Vec<supply_warnings::Warning>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    expected_revision: u64,
    values: BTreeMap<String, Option<f64>>,
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn validate(d: &Definition, value: f64) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!("{} must be a number.", d.label));
    }
    if d.kind == Kind::Integer && value.fract() != 0.0 {
        return Err(format!("{} must be a whole number.", d.label));
    }
    if value < d.min || value > d.max {
        return Err(format!(
            "{} must be between {} and {} {}.",
            d.label, d.min, d.max, d.unit
        ));
    }
    Ok(())
}

impl Store {
    fn view(inner: &Inner, principal: Option<&AuthPrincipal>) -> ListView {
        let values = Values::from_saved(&inner.file.values);
        ListView {
            version: FILE_VERSION,
            revision: inner.file.revision,
            parameters: DEFINITIONS
                .iter()
                .map(|d| {
                    let saved = inner.file.values.get(d.id);
                    ParameterView {
                        id: d.id,
                        label: d.label,
                        section: d.section,
                        group: d.group,
                        unit: d.unit,
                        kind: d.kind,
                        min: d.min,
                        max: d.max,
                        step: d.step,
                        default: d.default,
                        value: values.get(d.id),
                        configured: saved.is_some(),
                        help: d.help,
                        edit_permission: d.edit,
                        editable: principal.is_some_and(|p| d.edit.allows(p)),
                        updated_at_ms: saved.map(|s| s.updated_at_ms),
                        updated_by: saved.map(|s| s.updated_by.clone()),
                        control: control(d.id).map(|(c, _)| c),
                        choices: control(d.id).map_or(&[], |(_, c)| c),
                    }
                })
                .collect(),
            warnings: Vec::new(),
        }
    }

    pub fn list(&self, principal: Option<&AuthPrincipal>) -> ListView {
        Self::view(&self.inner.lock().unwrap(), principal)
    }

    pub fn audit(&self) -> Vec<AuditEntry> {
        self.inner.lock().unwrap().file.audit.clone()
    }

    /// Reads the saved file from the station's data directory. An unreadable
    /// file or an out-of-range value is ignored (the default applies) and
    /// logged, so a bad file never stops the station.
    pub fn load(&self, dir: PathBuf) {
        let path = dir.join(FILE);
        let mut file = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<File>(&bytes).unwrap_or_else(|e| {
                log::warn!(
                    "Ignoring unreadable {} ({e}); station parameters use their defaults.",
                    path.display()
                );
                File::default()
            }),
            Err(_) => File::default(),
        };
        file.version = FILE_VERSION;
        file.values.retain(|id, saved| match definition(id) {
            Some(d) => validate(d, saved.value)
                .map_err(|e| log::warn!("Ignoring the saved {id}: {e}"))
                .is_ok(),
            None => {
                log::warn!("Ignoring the saved unknown station parameter {id}");
                false
            }
        });
        let mut inner = self.inner.lock().unwrap();
        inner.file = file;
        inner.data_dir = Some(dir);
        publish(Values::from_saved(&inner.file.values));
    }

    fn save(inner: &Inner) -> std::io::Result<()> {
        use std::io::Write;
        let Some(dir) = &inner.data_dir else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE);
        let tmp = path.with_extension("pending");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(&inner.file).unwrap_or_default())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    }

    /// Validates and applies one update; returns the audit entries written.
    pub(crate) fn update(
        &self,
        principal: &AuthPrincipal,
        body: &[u8],
    ) -> Result<Vec<AuditEntry>, (StatusCode, String)> {
        if body.len() > MAX_BODY_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large".into()));
        }
        let update: Update = serde_json::from_slice(body).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid station parameters: {e}"),
            )
        })?;
        if update.values.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "No parameter to change".into()));
        }
        let mut checked = Vec::new();
        for (id, value) in &update.values {
            let d = definition(id).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Unknown station parameter {id}"),
                )
            })?;
            if !d.edit.allows(principal) {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("Changing {} requires {}.", d.label, d.edit.refusal()),
                ));
            }
            if let Some(value) = value {
                validate(d, *value).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
            }
            checked.push((d, *value));
        }
        let actor = principal
            .username
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "anonymous".into());
        let mut inner = self.inner.lock().unwrap();
        if inner.file.revision != update.expected_revision {
            return Err((
                StatusCode::CONFLICT,
                "The station parameters changed since they were read. Reload and try again.".into(),
            ));
        }
        let before = Values::from_saved(&inner.file.values);
        let previous = (inner.file.values.clone(), inner.file.audit.len());
        let at_ms = now_ms();
        let mut entries = Vec::new();
        for (d, value) in checked {
            let from = before.get(d.id);
            let changed = match value {
                Some(v) => {
                    let differs = inner.file.values.get(d.id).map(|s| s.value) != Some(v);
                    if differs {
                        inner.file.values.insert(
                            d.id.to_string(),
                            Saved {
                                value: v,
                                updated_at_ms: at_ms,
                                updated_by: actor.clone(),
                            },
                        );
                    }
                    differs
                }
                None => inner.file.values.remove(d.id).is_some(),
            };
            if changed {
                entries.push(AuditEntry {
                    at_ms,
                    by: actor.clone(),
                    id: d.id.to_string(),
                    label: d.label.to_string(),
                    from,
                    to: value.unwrap_or(d.default),
                    reset: value.is_none(),
                });
            }
        }
        if entries.is_empty() {
            return Ok(entries);
        }
        inner.file.revision += 1;
        inner.file.audit.extend(entries.iter().cloned());
        let excess = inner.file.audit.len().saturating_sub(AUDIT_LIMIT);
        inner.file.audit.drain(..excess);
        if let Err(error) = Self::save(&inner) {
            inner.file.values = previous.0;
            inner.file.revision -= 1;
            let keep = previous.1.min(inner.file.audit.len());
            inner.file.audit.truncate(keep);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Station parameters were not saved: {error}"),
            ));
        }
        publish(Values::from_saved(&inner.file.values));
        Ok(entries)
    }
}

fn describe(entry: &AuditEntry) -> String {
    let d = definition(&entry.id);
    let unit = d.map_or("", |d| d.unit);
    if entry.reset {
        format!(
            "{} reset to its default {} {unit} (was {} {unit})",
            entry.label, entry.to, entry.from
        )
    } else {
        format!("{} {} -> {} {unit}", entry.label, entry.from, entry.to)
    }
}

/// Reads the saved parameters from the station's data directory (beside the
/// station database). Called once at start.
pub(crate) fn load(state: &AppState, dir: &Path) {
    state.station_parameters.load(dir.to_path_buf());
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PATH, get(get_list).put(put_list))
        .route(AUDIT_PATH, get(get_audit))
}

/// The list alone, as a replay bundle snapshots it.
pub fn bundle_routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_list))
}

fn no_store(value: impl Serialize) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
}

/// The list as served: with the set points above their regulator now.
fn list_with_warnings(state: &AppState, principal: &AuthPrincipal) -> ListView {
    let mut list = state.station_parameters.list(Some(principal));
    list.warnings = supply_warnings::current(state);
    list
}

async fn get_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => no_store(list_with_warnings(&state, &principal)),
        Err(response) => response,
    }
}

async fn get_audit(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    no_store(json!({"entries": state.station_parameters.audit()}))
}

async fn put_list(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    match state.station_parameters.update(&principal, &body) {
        Ok(entries) => {
            if !entries.is_empty() {
                let text = format!(
                    "Station parameters changed by {}: {}.",
                    entries[0].by,
                    entries.iter().map(describe).collect::<Vec<_>>().join(", ")
                );
                log::info!("{text}");
                crate::web::persist_message_db_only(&state, text);
            }
            no_store(list_with_warnings(&state, &principal))
        }
        Err((status, text)) => {
            let mut body = json!({"error": text});
            if status == StatusCode::CONFLICT {
                body["current"] = serde_json::to_value(list_with_warnings(&state, &principal))
                    .unwrap_or(Value::Null);
            }
            (status, Json(body)).into_response()
        }
    }
}

#[cfg(test)]
mod tests;
