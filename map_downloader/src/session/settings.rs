//! The settings screen's registry. Every setting is one entry in DEFS: its
//! key, label, description, type, when a change takes effect and how it maps
//! to the phases' environment. Adding a setting is adding one entry here
//! (and, for a live setting, a key in crate::live::apply).
use std::collections::BTreeMap;

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Applied to the running phase at once (and every later one).
    Live,
    /// Used from the next phase on.
    NextPhase,
    /// Needs the run restarted (R on the settings screen).
    Restart,
}

impl Scope {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::NextPhase => "next phase",
            Self::Restart => "restart",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Bool,
    Number {
        min: f64,
        max: f64,
        step: f64,
    },
    /// One of these; the first argument is the detected interfaces.
    Choice(fn(&[String]) -> Vec<String>),
    /// Free text, checked by the validator.
    Text,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl Value {
    pub(crate) fn display(&self) -> String {
        match self {
            Self::Bool(true) => "on".into(),
            Self::Bool(false) => "off".into(),
            Self::Number(n) if n.fract() == 0.0 => format!("{n:.0}"),
            Self::Number(n) => format!("{n}"),
            Self::Text(t) => t.clone(),
        }
    }
    pub(crate) fn as_bool(&self) -> bool {
        matches!(self, Self::Bool(true))
    }
    pub(crate) fn as_number(&self) -> f64 {
        match self {
            Self::Number(n) => *n,
            _ => 0.0,
        }
    }
    pub(crate) fn as_text(&self) -> &str {
        match self {
            Self::Text(t) => t,
            _ => "",
        }
    }
}

/// The environment a value sets for the phases: None unsets the variable.
type Encode = fn(&Value) -> Option<String>;
/// The starting value from the session's environment.
type Decode = fn(&dyn Fn(&str) -> Option<String>) -> Value;

pub(crate) struct Def {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub scope: Scope,
    /// The overall plan is recounted before the next phase.
    pub replan: bool,
    /// The phases' environment variable (None: the session uses the value).
    pub env: Option<(&'static str, Encode)>,
    pub decode: Decode,
    pub validate: fn(&Value) -> Result<(), String>,
}

fn ok(_: &Value) -> Result<(), String> {
    Ok(())
}

fn number_env(v: &Value) -> Option<String> {
    Some(v.display())
}

fn positive_or_unset(v: &Value) -> Option<String> {
    (v.as_number() > 0.0).then(|| v.display())
}

fn parsed(get: &dyn Fn(&str) -> Option<String>, key: &str, default: f64) -> Value {
    Value::Number(
        get(key)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(default),
    )
}

fn truthy(get: &dyn Fn(&str) -> Option<String>, key: &str) -> bool {
    get(key).is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn layer_on(get: &dyn Fn(&str) -> Option<String>, layer: &str) -> Value {
    Value::Bool(get("MAP_SESSION_PHASES").is_none_or(|p| p.split(',').any(|n| n.trim() == layer)))
}

fn interface_choices(detected: &[String]) -> Vec<String> {
    let mut out = vec!["normal".to_owned(), "auto".to_owned()];
    out.extend(detected.iter().cloned());
    out
}

fn validate_regions(v: &Value) -> Result<(), String> {
    let text = v.as_text().trim();
    if text.is_empty() {
        return Ok(());
    }
    crate::profile::parse_regions(text)
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

/// Every setting, in screen order.
pub(crate) const DEFS: &[Def] = &[
    Def {
        key: "concurrency",
        label: "Concurrency",
        help: "Tile requests in flight at once (MAP_MAX_CONCURRENT). Lowering applies live; raising above the value the phase started with applies from the next phase (it sized the file limits).",
        kind: Kind::Number {
            min: 1.0,
            max: 4096.0,
            step: 16.0,
        },
        scope: Scope::Live,
        replan: false,
        env: Some(("MAP_MAX_CONCURRENT", number_env)),
        decode: |get| {
            let direct = get("MAP_DIRECT_INTERFACE").is_some();
            parsed(
                get,
                "MAP_MAX_CONCURRENT",
                crate::concurrency(None, direct) as f64,
            )
        },
        validate: ok,
    },
    Def {
        key: "bandwidth",
        label: "Bandwidth cap (MiB/s)",
        help: "Downloaded bytes per second across all requests (MAP_MAX_BANDWIDTH_MIBPS); 0 turns the cap off.",
        kind: Kind::Number {
            min: 0.0,
            max: 1000.0,
            step: 0.5,
        },
        scope: Scope::Live,
        replan: false,
        env: Some(("MAP_MAX_BANDWIDTH_MIBPS", number_env)),
        decode: |get| {
            parsed(
                get,
                "MAP_MAX_BANDWIDTH_MIBPS",
                crate::DEFAULT_MAX_BANDWIDTH_MIBPS,
            )
        },
        validate: ok,
    },
    Def {
        key: "interface",
        label: "Interface",
        help: "Where requests go: normal (the system route, e.g. a VPN), auto (the default-route physical interface) or a named interface (MAP_DIRECT_INTERFACE). Switching applies live.",
        kind: Kind::Choice(interface_choices),
        scope: Scope::Live,
        replan: false,
        env: Some(("MAP_DIRECT_INTERFACE", |v| {
            (v.as_text() != "normal").then(|| v.as_text().to_owned())
        })),
        decode: |get| {
            Value::Text(
                get("MAP_DIRECT_INTERFACE")
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| "normal".into()),
            )
        },
        validate: ok,
    },
    Def {
        key: "fallback",
        label: "Normal-route fallback",
        help: "With an interface: let failing direct requests use the normal route temporarily (MAP_DIRECT_FALLBACK). Off keeps every request on the interface.",
        kind: Kind::Bool,
        scope: Scope::NextPhase,
        replan: false,
        env: Some(("MAP_DIRECT_FALLBACK", |v| {
            v.as_bool().then(|| "1".to_owned())
        })),
        decode: |get| Value::Bool(truthy(get, "MAP_DIRECT_FALLBACK")),
        validate: ok,
    },
    Def {
        key: "regions",
        label: "Regions",
        help: "High-detail regions, comma separated: urrg, ub, midland (MAP_REGIONS). Empty means the defaults. The plan is recounted before the next phase.",
        kind: Kind::Text,
        scope: Scope::NextPhase,
        replan: true,
        env: Some(("MAP_REGIONS", |v| {
            (!v.as_text().trim().is_empty()).then(|| v.as_text().trim().to_owned())
        })),
        decode: |get| Value::Text(get("MAP_REGIONS").unwrap_or_default()),
        validate: validate_regions,
    },
    Def {
        key: "imagery",
        label: "Layer: imagery",
        help: "Download the satellite imagery (tiles.sqlite3). Turning a layer on or off changes the phases still to come.",
        kind: Kind::Bool,
        scope: Scope::NextPhase,
        replan: false,
        env: None,
        decode: |get| layer_on(get, "imagery"),
        validate: ok,
    },
    Def {
        key: "terrain",
        label: "Layer: terrain",
        help: "Download the terrain DEM (terrain.sqlite3) for the 3D map.",
        kind: Kind::Bool,
        scope: Scope::NextPhase,
        replan: false,
        env: None,
        decode: |get| layer_on(get, "terrain"),
        validate: ok,
    },
    Def {
        key: "buildings",
        label: "Layer: buildings",
        help: "Download OpenStreetMap buildings (buildings.sqlite3) for the high-detail regions.",
        kind: Kind::Bool,
        scope: Scope::NextPhase,
        replan: false,
        env: None,
        decode: |get| layer_on(get, "buildings"),
        validate: ok,
    },
    Def {
        key: "overpass_urls",
        label: "Overpass hosts",
        help: "Buildings sources in order of preference, comma separated (MAP_BUILDINGS_OVERPASS_URLS). A chunk moves to the next host at once when one is busy, failing or slow. Empty means the defaults: overpass-api.de, lz4.overpass-api.de.",
        kind: Kind::Text,
        scope: Scope::NextPhase,
        replan: false,
        env: Some(("MAP_BUILDINGS_OVERPASS_URLS", |v| {
            let urls = crate::buildings::parse_urls(v.as_text());
            (!urls.is_empty()).then(|| urls.join(","))
        })),
        decode: |get| Value::Text(get("MAP_BUILDINGS_OVERPASS_URLS").unwrap_or_default()),
        validate: |v| crate::buildings::validate_urls(v.as_text()),
    },
    Def {
        key: "terrain_max_zoom",
        label: "Terrain max zoom",
        help: "Deepest DEM zoom (MAP_TERRAIN_MAX_ZOOM, 0-15).",
        kind: Kind::Number {
            min: 0.0,
            max: 15.0,
            step: 1.0,
        },
        scope: Scope::NextPhase,
        replan: true,
        env: Some(("MAP_TERRAIN_MAX_ZOOM", number_env)),
        decode: |get| {
            parsed(
                get,
                "MAP_TERRAIN_MAX_ZOOM",
                crate::layer::DEFAULT_TERRAIN_MAX_ZOOM as f64,
            )
        },
        validate: ok,
    },
    Def {
        key: "refresh_days",
        label: "Refresh older than (days)",
        help: "Refetch saved tiles and chunks fetched more than this many days ago (MAP_REFRESH_OLDER_THAN_DAYS); 0 keeps everything saved.",
        kind: Kind::Number {
            min: 0.0,
            max: 3650.0,
            step: 1.0,
        },
        scope: Scope::NextPhase,
        replan: true,
        env: Some(("MAP_REFRESH_OLDER_THAN_DAYS", positive_or_unset)),
        decode: |get| parsed(get, "MAP_REFRESH_OLDER_THAN_DAYS", 0.0),
        validate: ok,
    },
    Def {
        key: "prune",
        label: "Prune when complete",
        help: "default: remove data outside the coverage (the default regions are always kept); selected: keep only this run's selection; off: keep everything (MAP_PRUNE).",
        kind: Kind::Choice(|_| vec!["default".into(), "selected".into(), "off".into()]),
        scope: Scope::NextPhase,
        replan: false,
        env: Some(("MAP_PRUNE", |v| {
            (v.as_text() != "default").then(|| v.as_text().to_owned())
        })),
        decode: |get| {
            Value::Text(
                get("MAP_PRUNE")
                    .filter(|v| matches!(v.as_str(), "selected" | "off"))
                    .unwrap_or_else(|| "default".into()),
            )
        },
        validate: ok,
    },
    Def {
        key: "min_free_mib",
        label: "Disk reserve (MiB)",
        help: "Free space every write keeps on the disk (MAP_MIN_FREE_MIB).",
        kind: Kind::Number {
            min: 0.0,
            max: 1_048_576.0,
            step: 256.0,
        },
        scope: Scope::NextPhase,
        replan: false,
        env: Some(("MAP_MIN_FREE_MIB", number_env)),
        decode: |get| parsed(get, "MAP_MIN_FREE_MIB", 2048.0),
        validate: ok,
    },
    Def {
        key: "profile",
        label: "Profile",
        help: "groundstation (North America plus the regions) or rrls (the bounded recovery-station dataset); changes the dataset, so the run restarts (MAP_PROFILE).",
        kind: Kind::Choice(|_| vec!["groundstation".into(), "rrls".into()]),
        scope: Scope::Restart,
        replan: true,
        env: Some(("MAP_PROFILE", |v| Some(v.as_text().to_owned()))),
        decode: |get| Value::Text(get("MAP_PROFILE").unwrap_or_else(|| "groundstation".into())),
        validate: ok,
    },
];

/// The current values, parallel to DEFS.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub values: Vec<Value>,
    /// Changed restart-scope settings not yet applied by a restart.
    pub restart_pending: bool,
}

/// What a change means for the run.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub key: &'static str,
    pub scope: Scope,
    pub replan: bool,
    /// For a live setting: the value to send to the running phase.
    pub live_value: Option<String>,
}

impl Settings {
    pub(crate) fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            values: DEFS.iter().map(|d| (d.decode)(get)).collect(),
            restart_pending: false,
        }
    }

    pub(crate) fn from_env(env: &BTreeMap<String, String>) -> Self {
        Self::from_lookup(&|key| env.get(key).cloned())
    }

    pub(crate) fn index(key: &str) -> usize {
        DEFS.iter()
            .position(|d| d.key == key)
            .unwrap_or_else(|| panic!("unknown setting {key}"))
    }

    pub(crate) fn get(&self, key: &str) -> &Value {
        &self.values[Self::index(key)]
    }

    /// Sets a value (validated); returns what the change means.
    pub(crate) fn set(&mut self, index: usize, value: Value) -> Result<Option<Change>, String> {
        let def = &DEFS[index];
        let value = match (def.kind, value) {
            (Kind::Number { min, max, .. }, Value::Number(n)) => Value::Number(n.clamp(min, max)),
            (Kind::Number { .. }, Value::Text(t)) => Value::Number(
                t.trim()
                    .parse::<f64>()
                    .map_err(|_| format!("{}: not a number", def.label))?,
            )
            .clamp_to(def.kind),
            (_, v) => v,
        };
        (def.validate)(&value)?;
        if self.values[index] == value {
            return Ok(None);
        }
        self.values[index] = value;
        if def.scope == Scope::Restart {
            self.restart_pending = true;
        }
        Ok(Some(Change {
            key: def.key,
            scope: def.scope,
            replan: def.replan,
            live_value: (def.scope == Scope::Live).then(|| self.values[index].display()),
        }))
    }

    /// ←/→ on a setting: toggles a bool, steps a number, cycles a choice.
    pub(crate) fn adjust(
        &mut self,
        index: usize,
        delta: i32,
        interfaces: &[String],
    ) -> Result<Option<Change>, String> {
        let value = match (DEFS[index].kind, &self.values[index]) {
            (Kind::Bool, v) => Value::Bool(!v.as_bool()),
            (Kind::Number { step, .. }, v) => {
                Value::Number(v.as_number() + step * f64::from(delta))
            }
            (Kind::Choice(options), v) => {
                let options = options(interfaces);
                if options.is_empty() {
                    return Ok(None);
                }
                let at = options.iter().position(|o| o == v.as_text()).unwrap_or(0) as i64;
                let next = (at + i64::from(delta)).rem_euclid(options.len() as i64) as usize;
                Value::Text(options[next].clone())
            }
            (Kind::Text, _) => return Ok(None),
        };
        self.set(index, value)
    }

    /// The phases' environment: sets or removes each setting's variable.
    pub(crate) fn apply_env(&self, env: &mut BTreeMap<String, String>) {
        for (def, value) in DEFS.iter().zip(&self.values) {
            if let Some((var, encode)) = def.env {
                match encode(value) {
                    Some(v) => {
                        env.insert(var.to_owned(), v);
                    }
                    None => {
                        env.remove(var);
                    }
                }
            }
        }
    }

    /// The layers switched on, in run order.
    pub(crate) fn layers(&self) -> Vec<&'static str> {
        ["imagery", "terrain", "buildings"]
            .into_iter()
            .filter(|l| self.get(l).as_bool())
            .collect()
    }
}

impl Value {
    fn clamp_to(self, kind: Kind) -> Self {
        match (kind, self) {
            (Kind::Number { min, max, .. }, Value::Number(n)) => Value::Number(n.clamp(min, max)),
            (_, v) => v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn every_setting_is_described_and_unique() {
        let mut keys = std::collections::HashSet::new();
        for def in DEFS {
            assert!(keys.insert(def.key), "{} twice", def.key);
            assert!(!def.label.is_empty() && def.help.len() > 20, "{}", def.key);
        }
        let s = Settings::from_env(&BTreeMap::new());
        assert_eq!(s.values.len(), DEFS.len());
        assert_eq!(s.get("interface"), &Value::Text("normal".into()));
        assert_eq!(
            s.get("concurrency"),
            &Value::Number(crate::DEFAULT_MAX_CONCURRENT as f64)
        );
        assert_eq!(s.layers(), vec!["imagery", "terrain", "buildings"]);
    }

    #[test]
    fn values_come_from_the_environment_and_go_back_to_it() {
        let start = env(&[
            ("MAP_DIRECT_INTERFACE", "eth1"),
            ("MAP_MAX_BANDWIDTH_MIBPS", "0"),
            ("MAP_REGIONS", "urrg"),
            ("MAP_PRUNE", "off"),
            ("MAP_SESSION_PHASES", "imagery,buildings"),
            ("MAP_REFRESH_OLDER_THAN_DAYS", "30"),
        ]);
        let s = Settings::from_env(&start);
        assert_eq!(
            s.get("concurrency"),
            &Value::Number(crate::DEFAULT_DIRECT_MAX_CONCURRENT as f64)
        );
        assert_eq!(s.layers(), vec!["imagery", "buildings"]);
        let mut out = start.clone();
        s.apply_env(&mut out);
        assert_eq!(out.get("MAP_DIRECT_INTERFACE").unwrap(), "eth1");
        assert_eq!(out.get("MAP_MAX_BANDWIDTH_MIBPS").unwrap(), "0");
        assert_eq!(out.get("MAP_PRUNE").unwrap(), "off");
        assert_eq!(out.get("MAP_REFRESH_OLDER_THAN_DAYS").unwrap(), "30");
        assert!(!out.contains_key("MAP_DIRECT_FALLBACK"));
        // Back to the normal route and no refresh: the variables go away.
        let mut s = s;
        s.set(Settings::index("interface"), Value::Text("normal".into()))
            .unwrap();
        s.set(Settings::index("refresh_days"), Value::Number(0.0))
            .unwrap();
        s.apply_env(&mut out);
        assert!(!out.contains_key("MAP_DIRECT_INTERFACE"));
        assert!(!out.contains_key("MAP_REFRESH_OLDER_THAN_DAYS"));
    }

    #[test]
    fn changes_report_their_scope_and_live_value() {
        let mut s = Settings::from_env(&BTreeMap::new());
        let c = s
            .set(Settings::index("concurrency"), Value::Text("32".into()))
            .unwrap()
            .unwrap();
        assert_eq!(
            (c.key, c.scope, c.live_value.as_deref()),
            ("concurrency", Scope::Live, Some("32"))
        );
        // The same value again is no change.
        assert_eq!(
            s.set(Settings::index("concurrency"), Value::Number(32.0))
                .unwrap(),
            None
        );
        // Numbers clamp to their range and step.
        let i = Settings::index("terrain_max_zoom");
        s.set(i, Value::Number(15.0)).unwrap();
        assert_eq!(s.adjust(i, 1, &[]).unwrap(), None);
        assert!(s.adjust(i, -1, &[]).unwrap().unwrap().replan);
        assert_eq!(s.get("terrain_max_zoom"), &Value::Number(14.0));
        // Choices cycle through the detected interfaces.
        let i = Settings::index("interface");
        let ifaces = vec!["eth0".to_owned(), "wlan0".to_owned()];
        assert_eq!(
            s.adjust(i, 1, &ifaces)
                .unwrap()
                .unwrap()
                .live_value
                .as_deref(),
            Some("auto")
        );
        s.adjust(i, 1, &ifaces).unwrap();
        assert_eq!(s.get("interface").as_text(), "eth0");
        s.adjust(i, -3, &ifaces).unwrap();
        assert_eq!(s.get("interface").as_text(), "wlan0");
        // Bools toggle; a restart-scope change is remembered.
        let c = s
            .adjust(Settings::index("profile"), 1, &[])
            .unwrap()
            .unwrap();
        assert_eq!(c.scope, Scope::Restart);
        assert!(s.restart_pending);
        s.adjust(Settings::index("terrain"), 1, &[]).unwrap();
        assert_eq!(s.layers(), vec!["imagery", "buildings"]);
        // Validation rejects unknown regions and bad numbers.
        assert!(
            s.set(Settings::index("regions"), Value::Text("texas".into()))
                .is_err()
        );
        assert!(
            s.set(Settings::index("regions"), Value::Text("ub, urrg".into()))
                .is_ok()
        );
        assert!(
            s.set(Settings::index("bandwidth"), Value::Text("fast".into()))
                .is_err()
        );
    }

    #[test]
    fn overpass_hosts_are_an_ordered_validated_list() {
        let mut s = Settings::from_env(&BTreeMap::new());
        let i = Settings::index("overpass_urls");
        assert_eq!(s.get("overpass_urls").as_text(), "");
        let mut out = BTreeMap::new();
        s.apply_env(&mut out);
        assert!(!out.contains_key("MAP_BUILDINGS_OVERPASS_URLS"));
        assert!(s.set(i, Value::Text("ftp://x/api".into())).is_err());
        assert!(s.set(i, Value::Text("not a url".into())).is_err());
        let c = s
            .set(
                i,
                Value::Text(
                    "https://b.example/api/interpreter, https://a.example/api/interpreter".into(),
                ),
            )
            .unwrap()
            .unwrap();
        assert_eq!(c.scope, Scope::NextPhase);
        s.apply_env(&mut out);
        assert_eq!(
            out.get("MAP_BUILDINGS_OVERPASS_URLS").unwrap(),
            "https://b.example/api/interpreter,https://a.example/api/interpreter"
        );
    }
}
