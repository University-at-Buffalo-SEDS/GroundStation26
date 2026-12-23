//! The motor provider: who predicts a burn for the burn report's Predicted
//! column, the live motor prediction and the reruns of saved fires
//! (docs/motor-provider.md).
//!
//! - **FlightForge**, when its program is installed: the station runs it as a
//!   separate program through its versioned station API (`flightforge
//!   station --data DIR`, one JSON request and answer per run) and never links
//!   it (`flightforge.rs`).
//! - **The built-in model** (the hybrid model with the private motor data
//!   files, docs/motor-data.md) otherwise, labelled so with the reason
//!   FlightForge is not used.
//!
//! The FlightForge motor is the setting when set, else the station's default
//! for the station mode's purpose ([`DEFAULTS_FILE`] in FlightForge's private
//! data folder), else the only motor; otherwise the prediction is refused.
//!
//! The grain is explicit (`settings.rs`): the Motor grain setting lists the
//! grains the motor file defines. A prediction uses the grain an archived
//! record names, else the setting, else the motor file's own default; with
//! none of them it refuses with the reason. Every prediction carries its
//! provider, motor file identity and grain, and captures are stamped with
//! the setup at their start ([`capture_stamp`]).
//!
//! Advisory only: nothing here sends a command or changes station state.
use crate::burn_report::Predicted;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) mod builtin;
#[cfg(test)]
mod default_tests;
pub(crate) mod flightforge;
pub(crate) mod live;
pub(crate) mod settings;
#[cfg(test)]
mod tests;

/// The FlightForge program; unset or empty: [`DEFAULT_PROGRAM`].
pub const PROGRAM_ENV: &str = "SEDS_FLIGHTFORGE";
/// FlightForge's data folder (`motors/NAME/`, `cea/`); unset or empty: [`DEFAULT_DATA_DIR`].
pub const DATA_DIR_ENV: &str = "SEDS_FLIGHTFORGE_DATA_DIR";
/// The longest one FlightForge run may take, s; unset: [`DEFAULT_TIMEOUT_S`].
pub const TIMEOUT_ENV: &str = "SEDS_FLIGHTFORGE_TIMEOUT_S";
/// Under the working directory, as the motor data (`./data` is mounted at `/app/data` in Docker).
pub const DEFAULT_PROGRAM: &str = "data/flightforge/flightforge";
pub const DEFAULT_DATA_DIR: &str = "data/flightforge";
pub const DEFAULT_TIMEOUT_S: u64 = 30;
/// How long a provider check is reused before it is made again.
const STATUS_TTL: Duration = Duration::from_secs(30);

pub const FLIGHTFORGE: &str = "flightforge";
pub const BUILT_IN: &str = "built-in";

/// Where FlightForge is and how long it may take.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub program: PathBuf,
    pub data_dir: PathBuf,
    pub timeout: Duration,
}

impl Config {
    pub fn from_env() -> Self {
        let path = |env: &str, default: &str| {
            let p: PathBuf = std::env::var_os(env)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.into())
                .into();
            std::path::absolute(&p).unwrap_or(p)
        };
        let timeout = std::env::var(TIMEOUT_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_TIMEOUT_S);
        Self {
            program: path(PROGRAM_ENV, DEFAULT_PROGRAM),
            data_dir: path(DATA_DIR_ENV, DEFAULT_DATA_DIR),
            timeout: Duration::from_secs(timeout),
        }
    }
}

/// A motor file and the hash that identifies its version. Served as
/// `{name, sha256, sha256_short}`: `sha256_short` is the first 12 characters of
/// `sha256` for display (null with it); it is not read back. The built-in
/// model's file adds `derived_from`, the motor file its motor values were
/// written from (`{name, sha256, sha256_short}`, the sha256 FlightForge's
/// identity of that motor; docs/motor-data.md), when it names one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct MotorFile {
    pub name: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub derived_from: Option<Box<MotorFile>>,
}

/// Characters of [`MotorFile::sha256_short`].
pub const SHORT_SHA_CHARS: usize = 12;

impl MotorFile {
    /// The first [`SHORT_SHA_CHARS`] characters of the hash, for display.
    pub fn sha256_short(&self) -> Option<&str> {
        self.sha256
            .as_deref()
            .map(|h| h.get(..SHORT_SHA_CHARS).unwrap_or(h))
    }
}

impl Serialize for MotorFile {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("MotorFile", 4)?;
        st.serialize_field("name", &self.name)?;
        st.serialize_field("sha256", &self.sha256)?;
        st.serialize_field("sha256_short", &self.sha256_short())?;
        match &self.derived_from {
            Some(from) => st.serialize_field("derived_from", from)?,
            None => st.skip_field("derived_from")?,
        }
        st.end()
    }
}

/// One motor a provider offers, with the grains its file defines.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OfferedMotor {
    pub file: MotorFile,
    #[serde(default)]
    pub purpose: String,
    pub grains: Vec<String>,
    /// The motor file's own grain default, if it names one.
    pub grain_default: Option<String>,
    /// Why this motor cannot be used (its file is unreadable), else None.
    #[serde(default)]
    pub problem: Option<String>,
    /// A grain's plain label (FlightForge's `grains[].label`), by grain name;
    /// a grain without one is shown by its name.
    #[serde(default)]
    pub grain_labels: std::collections::BTreeMap<String, String>,
}

impl OfferedMotor {
    /// A grain as an operator reads it: its label, else its name.
    pub fn grain_label<'a>(&'a self, grain: &'a str) -> &'a str {
        self.grain_labels
            .get(grain)
            .map(String::as_str)
            .unwrap_or(grain)
    }
}

/// What the station's motor is for now. The station mode decides: a test
/// fire or an integrated ground test burns the static-fire motor on the
/// stand; every other mode (normal, HITL, testing) is the flight vehicle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    StaticFire,
    Flight,
}

impl Purpose {
    pub fn for_mode(mode: crate::station_mode::Mode) -> Self {
        use crate::station_mode::Mode;
        match mode {
            Mode::TestFire | Mode::IntegratedGroundTest => Self::StaticFire,
            Mode::Normal | Mode::Hitl | Mode::Testing => Self::Flight,
        }
    }
    /// The purpose of the station mode in force now.
    pub fn now() -> Self {
        Self::for_mode(crate::station_mode::local_mode())
    }
    /// The purpose of a recorded station mode (`test_fire`, `normal`, ...);
    /// None for an empty or unknown one.
    pub fn recorded(mode: &str) -> Option<Self> {
        serde_json::from_value(Value::String(mode.into()))
            .ok()
            .map(Self::for_mode)
    }
    /// The purpose a `setup.purpose` key names.
    pub fn from_key(key: &str) -> Option<Self> {
        [Self::StaticFire, Self::Flight]
            .into_iter()
            .find(|p| p.key() == key)
    }
    /// Its key in [`DEFAULTS_FILE`] and in `setup.purpose`.
    pub fn key(self) -> &'static str {
        match self {
            Self::StaticFire => "static_fire",
            Self::Flight => "flight",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::StaticFire => "static fire",
            Self::Flight => "flight",
        }
    }
}

/// The station's default FlightForge motor per purpose, in FlightForge's
/// data folder beside `motors/` (private, never in this repository; the
/// installer leaves it alone): `{"static_fire": "NAME", "flight": "NAME"}`.
pub const DEFAULTS_FILE: &str = "station_motor_defaults.json";

/// The default motors [`DEFAULTS_FILE`] names, or why it was not used.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MotorDefaults {
    pub static_fire: Option<String>,
    pub flight: Option<String>,
    /// Why the file was not used (unreadable, not valid); None when it is
    /// fine or simply absent.
    pub problem: Option<String>,
}

impl MotorDefaults {
    pub fn for_purpose(&self, purpose: Purpose) -> Option<&str> {
        match purpose {
            Purpose::StaticFire => self.static_fire.as_deref(),
            Purpose::Flight => self.flight.as_deref(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsFile {
    #[serde(default)]
    static_fire: Option<String>,
    #[serde(default)]
    flight: Option<String>,
}

/// Reads [`DEFAULTS_FILE`] from FlightForge's data folder. Absent: no
/// defaults. Unreadable or not valid: no defaults, with the problem.
pub fn read_defaults(cfg: &Config) -> MotorDefaults {
    let bytes = match std::fs::read(cfg.data_dir.join(DEFAULTS_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return MotorDefaults::default(),
        Err(e) => {
            return MotorDefaults {
                problem: Some(format!(
                    "{DEFAULTS_FILE} in FlightForge's data folder cannot be read ({}); no default motor is used.",
                    e.kind()
                )),
                ..MotorDefaults::default()
            };
        }
    };
    match serde_json::from_slice::<DefaultsFile>(&bytes) {
        Ok(f) => {
            let name = |v: Option<String>| v.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
            MotorDefaults {
                static_fire: name(f.static_fire),
                flight: name(f.flight),
                problem: None,
            }
        }
        Err(e) => MotorDefaults {
            problem: Some(format!(
                "{DEFAULTS_FILE} in FlightForge's data folder is not valid ({e}); no default motor is used. It holds {{\"static_fire\": \"NAME\", \"flight\": \"NAME\"}}."
            )),
            ..MotorDefaults::default()
        },
    }
}

/// Which provider the station offers now, and why.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Offer {
    /// [`FLIGHTFORGE`] or [`BUILT_IN`].
    pub provider: &'static str,
    pub label: String,
    /// Why the other provider is not used: with FlightForge, what it predicts;
    /// with the built-in model, why an installed FlightForge cannot be used.
    /// None when FlightForge is simply not installed: nothing asked for it, so
    /// the station shows no reason, warning or alert about it.
    pub inactive_reason: Option<String>,
    /// FlightForge's version, when it answered.
    pub program_version: Option<String>,
    /// The FlightForge commit installed (its answer's `program.commit`, else
    /// the installer's manifest), when known.
    pub program_commit: Option<String>,
    /// The FlightForge release installed (the installer's manifest `tag`, e.g.
    /// "v1.4.0"), when it installed a release.
    pub program_release: Option<String>,
    /// The station API version FlightForge speaks.
    pub api_version: Option<u64>,
    pub motors: Vec<OfferedMotor>,
    /// The station's default FlightForge motor per purpose ([`DEFAULTS_FILE`]);
    /// empty for the built-in model.
    pub motor_defaults: MotorDefaults,
    /// Why the provider's model cannot run at all (the built-in model without its data files).
    pub unavailable: Option<String>,
}

/// The configured program's file name: public messages name it, never its
/// absolute path.
pub(crate) fn program_name(cfg: &Config) -> String {
    cfg.program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "flightforge".into())
}

/// What FlightForge predicts when it is the motor provider.
pub const FLIGHTFORGE_REASON: &str = "FlightForge predicts the burns of the burn report, the live motor prediction, the saved-fire reruns and the Simulator page's runs.";

/// The offer for this configuration: FlightForge when its program answers,
/// else the built-in model with the reason.
pub fn check(cfg: &Config) -> Offer {
    if !cfg.program.is_file() {
        // Not installed is not a fault: the built-in model, and nothing to say.
        return builtin::offer(None);
    }
    match flightforge::describe(cfg, None) {
        Ok(d) => Offer {
            provider: FLIGHTFORGE,
            label: format!("FlightForge {}", d.program_version),
            inactive_reason: Some(FLIGHTFORGE_REASON.into()),
            program_version: Some(d.program_version),
            program_commit: d.program_commit.or_else(|| installed_commit(cfg)),
            program_release: installed_release(cfg),
            api_version: Some(flightforge::API_VERSION),
            unavailable: d.problem.clone(),
            motors: d.motors,
            motor_defaults: read_defaults(cfg),
        },
        Err(why) => builtin::offer(Some(format!(
            "FlightForge is installed but not usable: {why}"
        ))),
    }
}

/// The commit the station's FlightForge installer recorded beside the program
/// (`INSTALLED.json` in the data folder, written by scripts/flightforge_install.py).
pub(crate) fn installed_commit(cfg: &Config) -> Option<String> {
    short_commit(installed_manifest(cfg)?["commit"].as_str()?)
}

/// The release tag the installer recorded (`tag`, e.g. "v1.4.0"); None when it
/// installed a commit or branch asked for, or the tag is not a release tag.
pub(crate) fn installed_release(cfg: &Config) -> Option<String> {
    release_tag(installed_manifest(cfg)?["tag"].as_str()?)
}

fn installed_manifest(cfg: &Config) -> Option<Value> {
    let text = std::fs::read_to_string(cfg.data_dir.join(INSTALLED_MANIFEST)).ok()?;
    serde_json::from_str(&text).ok()
}

/// A release tag as results name it: `vMAJOR.MINOR.PATCH` with an optional
/// `-PRERELEASE` of letters, digits, dots and hyphens; None for anything else.
pub(crate) fn release_tag(text: &str) -> Option<String> {
    let t = text.trim();
    let rest = t.strip_prefix('v')?;
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    let ok_core = numbers.len() == 3
        && numbers
            .iter()
            .all(|n| !n.is_empty() && n.len() <= 9 && n.chars().all(|c| c.is_ascii_digit()));
    let ok_pre = pre.is_none_or(|p| {
        !p.is_empty()
            && p.len() <= 40
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    });
    (ok_core && ok_pre).then(|| t.to_owned())
}

/// The installer's manifest in FlightForge's data folder.
pub const INSTALLED_MANIFEST: &str = "INSTALLED.json";

/// A commit as results name it: its first 12 hex characters, None if it is not one.
pub(crate) fn short_commit(text: &str) -> Option<String> {
    let t = text.trim();
    (t.len() >= 7 && t.chars().all(|c| c.is_ascii_hexdigit())).then(|| t.chars().take(12).collect())
}

static STATUS: Mutex<Option<(Instant, Config, Offer)>> = Mutex::new(None);

/// The offer for the station's configuration, checked again after 30 s.
/// May run FlightForge (`describe`): call it off the async executor.
pub fn status() -> Offer {
    let cfg = Config::from_env();
    if let Some((at, c, offer)) = STATUS.lock().unwrap().as_ref()
        && at.elapsed() < STATUS_TTL
        && *c == cfg
    {
        return offer.clone();
    }
    let offer = run_blocking(|| check(&cfg));
    *STATUS.lock().unwrap() = Some((Instant::now(), cfg, offer.clone()));
    offer
}

/// The last offer checked, without running anything (None before the first check).
pub fn last_status() -> Option<Offer> {
    STATUS.lock().unwrap().as_ref().map(|s| s.2.clone())
}

/// Runs a blocking call; on a multi-thread runtime's worker it tells the
/// runtime first, so a FlightForge run never stalls other requests.
pub(crate) fn run_blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Where the grain of a prediction came from.
pub const GRAIN_FROM_RECORD: &str = "record";
pub const GRAIN_FROM_SETTING: &str = "setting";
pub const GRAIN_FROM_MOTOR_FILE: &str = "motor_file_default";

/// The grain to burn: the record's (an archived fire names what it burned),
/// else the setting, else the motor file's default. Each must be one the
/// motor file defines; with none of them the prediction is refused.
pub fn resolve_grain(
    motor: &OfferedMotor,
    record: Option<&str>,
    setting: Option<&str>,
) -> Result<(String, &'static str), String> {
    let defined = |g: &str| motor.grains.iter().any(|x| x == g);
    let list = || motor.grains.join(", ");
    let name = &motor.file.name;
    if let Some(g) = record.filter(|g| !g.is_empty()) {
        return if defined(g) {
            Ok((g.to_owned(), GRAIN_FROM_RECORD))
        } else {
            Err(format!(
                "The record's grain {g} is not defined by the motor file {name} (it defines {}).",
                list()
            ))
        };
    }
    if let Some(g) = setting {
        return if defined(g) {
            Ok((g.to_owned(), GRAIN_FROM_SETTING))
        } else {
            Err(format!(
                "The Motor grain setting {g} is not defined by the motor file {name} (it defines {}). Choose a grain in Settings > Ground Station > Motor prediction.",
                list()
            ))
        };
    }
    match motor.grain_default.as_deref() {
        Some(g) if defined(g) => Ok((g.to_owned(), GRAIN_FROM_MOTOR_FILE)),
        _ => Err(format!(
            "No grain: the motor file {name} has no grain default and the Motor grain setting is not set. Choose one of {} in Settings > Ground Station > Motor prediction.",
            list()
        )),
    }
}

/// Where the motor of a prediction came from.
pub const MOTOR_FROM_SETTING: &str = "setting";
pub const MOTOR_FROM_DEFAULT: &str = "station_default";
pub const MOTOR_FROM_ONLY: &str = "only_motor";

/// The motor a prediction uses and where it came from: the FlightForge
/// motor setting when it is set (it always wins), else the station's default
/// for this purpose ([`DEFAULTS_FILE`]), else the only usable motor. A default
/// that names a missing or broken motor refuses; it never falls back to
/// another motor. The built-in provider has one motor file.
pub fn resolve_motor_for<'a>(
    offer: &'a Offer,
    setting: Option<&str>,
    purpose: Purpose,
) -> Result<(&'a OfferedMotor, &'static str), String> {
    let usable: Vec<&OfferedMotor> = offer
        .motors
        .iter()
        .filter(|m| m.problem.is_none())
        .collect();
    let flightforge = offer.provider == FLIGHTFORGE;
    let default = flightforge
        .then(|| offer.motor_defaults.for_purpose(purpose))
        .flatten();
    let (chosen, source) = match (setting.filter(|_| flightforge), default) {
        (Some(name), _) => (
            offer
                .motors
                .iter()
                .find(|m| m.file.name == name)
                .ok_or_else(|| {
                    format!(
                        "The FlightForge motor setting {name} is not in FlightForge's data folder (it has {}).",
                        names(&offer.motors)
                    )
                })?,
            MOTOR_FROM_SETTING,
        ),
        (None, Some(name)) => (
            offer
                .motors
                .iter()
                .find(|m| m.file.name == name)
                .ok_or_else(|| {
                    format!(
                        "The station's default FlightForge motor for {} ({name}, named in {DEFAULTS_FILE}) is not in FlightForge's data folder (it has {}). Choose the FlightForge motor in Settings > Ground Station > Motor prediction.",
                        purpose.label(),
                        names(&offer.motors)
                    )
                })?,
            MOTOR_FROM_DEFAULT,
        ),
        (None, None) if usable.len() == 1 => (usable[0], MOTOR_FROM_ONLY),
        (None, None) if usable.is_empty() => {
            return Err(offer.unavailable.clone().unwrap_or_else(|| {
                format!("{} offers no usable motor file.", offer.label)
            }));
        }
        (None, None) => {
            let why = match &offer.motor_defaults.problem {
                Some(problem) => format!(" {problem}"),
                None => format!(" No station default is set for {}.", purpose.label()),
            };
            return Err(format!(
                "Choose the FlightForge motor in Settings > Ground Station > Motor prediction (FlightForge has {}).{why}",
                names(&offer.motors)
            ));
        }
    };
    match &chosen.problem {
        Some(why) => Err(why.clone()),
        None => Ok((chosen, source)),
    }
}

fn names(motors: &[OfferedMotor]) -> String {
    let v: Vec<&str> = motors.iter().map(|m| m.file.name.as_str()).collect();
    if v.is_empty() {
        "none".into()
    } else {
        v.join(", ")
    }
}

/// The conditions of one burn.
#[derive(Clone, Debug, PartialEq)]
pub struct BurnQuery {
    pub fill_kg: f64,
    pub tank_c: f64,
    pub supercharge_psig: f64,
    pub ambient_pa: f64,
    /// The grain an archived record names (None: the setting or the file's default).
    pub record_grain: Option<String>,
}

impl BurnQuery {
    fn key(&self) -> String {
        format!(
            "{:.3}|{:.2}|{:.1}|{:.0}|{}",
            self.fill_kg,
            self.tank_c,
            self.supercharge_psig,
            self.ambient_pa,
            self.record_grain.as_deref().unwrap_or("")
        )
    }
}

/// The motor setup a prediction would use now: provider, motor file and
/// grain, or why there is none. Stamped into captures and burn reports.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Setup {
    pub provider: String,
    pub provider_label: String,
    pub motor: Option<MotorFile>,
    pub grain: Option<String>,
    /// The grain's plain label (FlightForge's), else its name.
    pub grain_label: Option<String>,
    pub grain_source: Option<String>,
    /// The purpose of the station mode (`static_fire` or `flight`).
    pub purpose: Option<String>,
    /// Where the motor came from: `setting`, `station_default` or `only_motor`.
    pub motor_source: Option<String>,
    /// Why this motor, for the operator: "set by NAME", "default for static
    /// fire", "the only motor".
    pub motor_reason: Option<String>,
    /// Why no prediction can be made with this setup.
    pub refusal: Option<String>,
}

/// The setup for an offer and the saved settings.
pub fn setup_for(offer: &Offer, chosen: &settings::Chosen, record_grain: Option<&str>) -> Setup {
    setup_for_purpose(offer, chosen, record_grain, Purpose::now())
}

/// [`setup_for`] for a given purpose.
pub fn setup_for_purpose(
    offer: &Offer,
    chosen: &settings::Chosen,
    record_grain: Option<&str>,
    purpose: Purpose,
) -> Setup {
    let mut s = Setup {
        provider: offer.provider.into(),
        provider_label: offer.label.clone(),
        purpose: Some(purpose.key().into()),
        ..Setup::default()
    };
    let resolved = resolve_motor_for(offer, chosen.flightforge_motor.as_deref(), purpose).and_then(
        |(m, source)| {
            s.motor = Some(m.file.clone());
            s.motor_source = Some(source.into());
            s.motor_reason = Some(match source {
                MOTOR_FROM_SETTING => match settings::updated_by(settings::FLIGHTFORGE_MOTOR) {
                    Some(by) => format!("set by {by}"),
                    None => "set in Settings > Ground Station > Motor prediction".into(),
                },
                MOTOR_FROM_DEFAULT => format!("default for {}", purpose.label()),
                _ => "the only motor".into(),
            });
            resolve_grain(m, record_grain, chosen.grain.as_deref())
                .map(|(g, from)| (m.grain_label(&g).to_owned(), g, from))
        },
    );
    match resolved {
        Ok((label, g, from)) => {
            s.grain = Some(g);
            s.grain_label = Some(label);
            s.grain_source = Some(from.into());
        }
        Err(why) => s.refusal = Some(why),
    }
    s
}

/// The setup a prediction would use now, for the station mode in force now
/// (may run FlightForge's describe once every 30 s). Live work uses it; a
/// recording's report uses [`review_setup`].
pub fn current_setup() -> Setup {
    setup_for(&status(), &settings::chosen(), None)
}

/// The purpose of a recording's burn report: its recorded station mode, else
/// the purpose in the capture's stamp; a recording with neither (from before
/// both were kept) gets the station mode in force now.
pub fn review_purpose(mode: Option<&str>, stamp: Option<&Setup>) -> Purpose {
    mode.and_then(Purpose::recorded)
        .or_else(|| stamp?.purpose.as_deref().and_then(Purpose::from_key))
        .unwrap_or_else(Purpose::now)
}

/// The setup a recording's burn report carries: the capture's stamp; without
/// one (a capture from before stamps, a plain recording) the setup the
/// station uses now for the recording's purpose, so `motor_setup_mismatch`
/// cannot fire. May run FlightForge's describe once every 30 s.
pub fn review_setup(stamp: Option<Setup>, purpose: Purpose) -> Setup {
    stamp.unwrap_or_else(|| setup_for_purpose(&status(), &settings::chosen(), None, purpose))
}

/// The setup stamped into a capture's details (`motor_setup`), if any.
pub fn stamped(details: &Value) -> Option<Setup> {
    serde_json::from_value(details.get("motor_setup")?.clone()).ok()
}

/// The setup to stamp into a capture at its start. Never runs FlightForge:
/// it uses the last provider check.
pub fn capture_stamp() -> Value {
    match last_status() {
        Some(offer) => serde_json::to_value(setup_for(&offer, &settings::chosen(), None))
            .unwrap_or(Value::Null),
        None => json!({"refusal": "The motor provider was not checked yet."}),
    }
}

static CACHE: Mutex<Vec<(String, Predicted)>> = Mutex::new(Vec::new());
const CACHE_SIZE: usize = 64;

/// A failed FlightForge run for a key: its reason, when, and how many times
/// in a row it failed. The same prediction is not run again before
/// [`backoff`] has passed, so a broken install or a refused input does not
/// start FlightForge at every recompute.
struct Failure {
    key: String,
    why: String,
    at: Instant,
    count: u32,
}
static FAILURES: Mutex<Vec<Failure>> = Mutex::new(Vec::new());
/// The first wait after a failure; it doubles with each failure in a row.
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(30);
pub const FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(600);

/// How long a key that failed `count` times in a row is not run again.
pub fn backoff(count: u32) -> Duration {
    FAILURE_BACKOFF
        .saturating_mul(1 << count.saturating_sub(1).min(5))
        .min(FAILURE_BACKOFF_MAX)
}

fn recent_failure(key: &str) -> Option<String> {
    FAILURES
        .lock()
        .unwrap()
        .iter()
        .find(|f| f.key == key && f.at.elapsed() < backoff(f.count))
        .map(|f| f.why.clone())
}

fn record_failure(key: &str, why: &str) {
    let mut failures = FAILURES.lock().unwrap();
    match failures.iter_mut().find(|f| f.key == key) {
        Some(f) => {
            f.count = f.count.saturating_add(1);
            f.at = Instant::now();
            f.why = why.to_owned();
        }
        None => {
            if failures.len() >= CACHE_SIZE {
                failures.remove(0);
            }
            failures.push(Failure {
                key: key.to_owned(),
                why: why.to_owned(),
                at: Instant::now(),
                count: 1,
            });
        }
    }
}

/// The burn for these conditions with the station's provider, its motor for
/// `purpose` (a recording's, not the mode in force now) and grain, or why
/// there is none. May run FlightForge (bounded by its timeout).
pub fn predict_for_purpose(q: &BurnQuery, purpose: Purpose) -> Result<Predicted, String> {
    let (cfg, chosen) = (Config::from_env(), settings::chosen());
    predict_with_purpose(&cfg, &status(), &chosen, q, purpose, None)
}

/// The burn for the station mode in force now ([`predict_for_purpose`]),
/// stopped (and a FlightForge run killed) when `cancel` is set.
pub fn predict_cancellable(
    q: &BurnQuery,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Predicted, String> {
    predict_with(
        &Config::from_env(),
        &status(),
        &settings::chosen(),
        q,
        Some(cancel),
    )
}

/// [`predict_cancellable`] with an explicit configuration, offer and settings; `cancel`
/// stops a FlightForge run (its process is killed).
pub fn predict_with(
    cfg: &Config,
    offer: &Offer,
    chosen: &settings::Chosen,
    q: &BurnQuery,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Predicted, String> {
    predict_with_purpose(cfg, offer, chosen, q, Purpose::now(), cancel)
}

/// [`predict_with`] with the motor for `purpose`.
pub fn predict_with_purpose(
    cfg: &Config,
    offer: &Offer,
    chosen: &settings::Chosen,
    q: &BurnQuery,
    purpose: Purpose,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Predicted, String> {
    if !(q.fill_kg > 0.1 && q.tank_c.is_finite() && q.ambient_pa > 0.0) {
        return Err("No fill reading or tank state for a prediction.".into());
    }
    if let Some(why) = offer
        .unavailable
        .as_ref()
        .filter(|_| offer.motors.is_empty())
    {
        return Err(why.clone());
    }
    let (motor, _) = resolve_motor_for(offer, chosen.flightforge_motor.as_deref(), purpose)?;
    let (grain, from) = resolve_grain(motor, q.record_grain.as_deref(), chosen.grain.as_deref())?;
    let key = format!(
        "{}|{}|{}|{grain}|{}",
        offer.provider,
        motor.file.name,
        motor.file.sha256.as_deref().unwrap_or(""),
        q.key()
    );
    if let Some(hit) = CACHE.lock().unwrap().iter().find(|e| e.0 == key) {
        let mut p = hit.1.clone();
        p.grain_source = Some(from.into());
        return Ok(p);
    }
    let mut p = if offer.provider == FLIGHTFORGE {
        // A refusal belongs to these conditions; any other failure (a crash, a
        // timeout, a broken answer) to the program and motor, whatever the conditions.
        let program_key = format!(
            "program|{}|{}|{}",
            cfg.program.display(),
            motor.file.name,
            motor.file.sha256.as_deref().unwrap_or("")
        );
        if let Some(why) = recent_failure(&key).or_else(|| recent_failure(&program_key)) {
            return Err(why);
        }
        let run =
            run_blocking(|| flightforge::predict_burn(cfg, &motor.file.name, &grain, q, cancel));
        match run {
            Ok(p) => {
                FAILURES
                    .lock()
                    .unwrap()
                    .retain(|f| f.key != key && f.key != program_key);
                p
            }
            Err(why) => {
                // A cancelled run says nothing about the next one.
                if !cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    let refused = why.starts_with(flightforge::REFUSED);
                    record_failure(if refused { &key } else { &program_key }, &why);
                }
                return Err(why);
            }
        }
    } else {
        builtin::predict(&grain, q)?
    };
    p.provider = Some(offer.provider.into());
    p.provider_label = Some(offer.label.clone());
    // FlightForge names the version it burned; the built-in model's is its pinned file.
    p.motor_file.get_or_insert_with(|| motor.file.clone());
    p.grain_source = Some(from.into());
    let mut cache = CACHE.lock().unwrap();
    if cache.len() >= CACHE_SIZE {
        cache.remove(0);
    }
    cache.push((key, p.clone()));
    Ok(p)
}

/// A report's mismatch between the prediction's motor setup and the setup
/// stamped into its capture (or configured now), as a message; None when
/// they agree or either is unknown.
pub fn mismatch(stamped: &Setup, p: &Predicted) -> Option<String> {
    let mut diffs = Vec::new();
    if let Some(provider) = p.provider.as_deref()
        && !stamped.provider.is_empty()
        && stamped.provider != provider
    {
        diffs.push(format!(
            "provider {} at the capture, {} for the prediction",
            stamped.provider_label,
            p.provider_label.as_deref().unwrap_or(provider)
        ));
    }
    if let (Some(a), Some(b)) = (&stamped.motor, &p.motor_file) {
        if a.name != b.name {
            diffs.push(format!(
                "motor file {} at the capture, {} for the prediction",
                a.name, b.name
            ));
        } else if a.sha256.is_some() && b.sha256.is_some() && a.sha256 != b.sha256 {
            diffs.push(format!(
                "motor file {} changed since the capture (version {} then, {} now)",
                a.name,
                short(a.sha256.as_deref()),
                short(b.sha256.as_deref())
            ));
        }
    }
    if let Some(g) = &stamped.grain
        && g != &p.grain
    {
        diffs.push(format!(
            "grain {g} at the capture, {} for the prediction",
            p.grain
        ));
    }
    (!diffs.is_empty()).then(|| {
        format!(
            "The prediction does not use the motor setup of the capture: {}.",
            diffs.join("; ")
        )
    })
}

fn short(sha: Option<&str>) -> &str {
    sha.and_then(|s| s.get(..12)).unwrap_or("unknown")
}

/// What the app's FlightForge pages need from a station: FlightForge's worker
/// protocol (`system.describe`, `runs.*`, `settings.*` over JSON-RPC) through
/// a station bridge. This station does not serve it yet, so it never lists it.
pub const PAGES_CAPABILITY: &str = "worker_rpc";

/// What this station does with FlightForge for an offer: `predict_burn`
/// (burn predictions) and `simulator_runs` (the Simulator page's runs fly
/// FlightForge's burn).
pub fn capabilities(offer: &Offer) -> Vec<&'static str> {
    if offer.provider == FLIGHTFORGE {
        vec!["predict_burn", "simulator_runs"]
    } else {
        Vec::new()
    }
}

/// The model the Simulator page's runs fly, for an offer: FlightForge when
/// it is the motor provider, else the built-in model. `reason` says once,
/// plainly, why an installed FlightForge is not used; null with FlightForge
/// and when FlightForge is not installed (nothing asked for it, so nothing
/// mentions it).
pub fn simulator_model(offer: &Offer) -> Value {
    let reason = match &offer.inactive_reason {
        Some(why) if offer.provider != FLIGHTFORGE => Some(format!(
            "{}. The Simulator runs the built-in model.",
            why.trim_end().trim_end_matches('.')
        )),
        _ => None,
    };
    json!({
        "provider": offer.provider,
        "label": offer.label,
        "program_version": offer.program_version,
        "program_commit": offer.program_commit,
        "program_release": offer.program_release,
        "api_version": offer.api_version,
        "reason": reason,
    })
}

/// The body of `GET /api/station/simulator` for an offer.
///
/// `provider` is the app's one sidebar entry: `flightforge` only when the
/// station serves FlightForge's pages ([`PAGES_CAPABILITY`]), else `station`
/// (the Simulator page), with `inactive_reason` saying why the other is not
/// shown. `label` names the one entry: "FlightForge" when FlightForge's burn
/// runs the page, else "Simulator"; `title` is the page's title ("Simulator ·
/// FlightForge"); `model` is the model its runs fly ([`simulator_model`]).
/// `motor_provider` is who predicts the burns.
pub fn simulator_body(offer: &Offer) -> Value {
    let caps = capabilities(offer);
    let pages = caps.contains(&PAGES_CAPABILITY);
    let (provider, label, title, reason) = if pages {
        (
            "flightforge",
            "FlightForge".to_owned(),
            "FlightForge".to_owned(),
            "This station serves FlightForge's pages; the built-in Simulator is not shown."
                .to_owned(),
        )
    } else if offer.provider == FLIGHTFORGE {
        (
            "station",
            "FlightForge".to_owned(),
            "Simulator · FlightForge".to_owned(),
            "The Simulator page's runs fly FlightForge's motor model. This station does not serve FlightForge's own pages (its worker API) yet.".to_owned(),
        )
    } else {
        // The Simulator on the built-in model: why (installed but unusable) is `model.reason`.
        (
            "station",
            "Simulator".to_owned(),
            "Simulator".to_owned(),
            String::new(),
        )
    };
    let reason = (!reason.is_empty()).then_some(reason);
    json!({
        "provider": provider,
        "inactive_reason": reason,
        "label": label,
        "title": title,
        "program_version": offer.program_version,
        "api_version": offer.api_version,
        "capabilities": caps,
        "model": simulator_model(offer),
        "motor_provider": {
            "provider": offer.provider,
            "label": offer.label,
            "reason": offer.inactive_reason,
            "program_version": offer.program_version,
            "program_commit": offer.program_commit,
            "program_release": offer.program_release,
            "api_version": offer.api_version,
        },
    })
}

/// `GET /api/station/simulator` (public, read-only): the app's one sidebar
/// entry and the motor provider ([`simulator_body`]).
async fn get_simulator() -> axum::response::Response {
    use axum::response::IntoResponse;
    let body = match tokio::task::spawn_blocking(status).await {
        Ok(offer) => simulator_body(&offer),
        Err(_) => json!({"provider": "station", "inactive_reason": null, "label": "Simulator"}),
    };
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(body),
    )
        .into_response()
}

pub const SIMULATOR_PATH: &str = "/api/station/simulator";

pub fn routes() -> axum::Router<std::sync::Arc<crate::state::AppState>> {
    axum::Router::new()
        .route(SIMULATOR_PATH, axum::routing::get(get_simulator))
        .merge(settings::routes())
}

/// Checks the provider once at start, off the executor, so captures have a
/// stamp and the first prediction does not wait for it.
pub fn spawn_initial_check() {
    tokio::task::spawn_blocking(|| {
        let offer = status();
        match &offer.inactive_reason {
            Some(reason) => log::info!("Motor provider: {} ({reason})", offer.label),
            None => log::info!("Motor provider: {}", offer.label),
        }
    });
}
