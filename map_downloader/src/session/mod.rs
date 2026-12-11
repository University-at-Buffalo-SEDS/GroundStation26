//! `map_downloader --session`: one process runs a whole download (planning,
//! imagery, terrain, buildings) and owns the terminal.
//!
//! On a terminal it draws one full-screen UI (crate::session::app) for the
//! whole run, region picker included, and runs each phase as a headless
//! worker (this binary again, `MAP_EVENTS=1`, crate::events): workers keep
//! their per-phase process state (the layer, the selected regions, sockets
//! bound to an interface) apart, and a worker that crashes cannot leave the
//! terminal in raw mode. Off a terminal (CI, logs, `--non-interactive`) it
//! runs the same phases one after another with plain output, exactly as
//! download_map.py used to, and `--on-failure` decides about items that use
//! up their retries (crate::failures).
pub(crate) mod app;
pub(crate) mod protocol;
pub(crate) mod settings;
pub(crate) mod state;
pub(crate) mod view;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Includes building nothing (the binary is already built), but a full scan
/// of a large bundle on a slow SD card takes minutes.
const PLAN_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Args {
    pub phases: Vec<String>,
    pub test: bool,
    pub repairs: Vec<String>,
    pub pick_regions: bool,
    pub non_interactive: bool,
    pub on_failure: Option<String>,
}

impl Args {
    pub(crate) fn parse(raw: Vec<String>) -> Result<Self> {
        let mut out = Self::default();
        let mut it = raw.into_iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--phases" => {
                    let value = it.next().context("--phases needs a list")?;
                    out.phases = value
                        .split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
                "--test" => out.test = true,
                "--repair-tile" => out
                    .repairs
                    .push(it.next().context("--repair-tile needs Z/X/Y")?),
                "--pick-regions" => out.pick_regions = true,
                "--non-interactive" => out.non_interactive = true,
                "--on-failure" => {
                    out.on_failure = Some(
                        it.next()
                            .context("--on-failure needs quit, skip or retry")?,
                    )
                }
                other => bail!("unknown --session argument {other:?}"),
            }
        }
        if out.phases.is_empty() {
            out.phases = state::PHASE_NAMES.iter().map(|p| (*p).to_owned()).collect();
        }
        for p in &out.phases {
            ensure!(
                state::PHASE_NAMES.contains(&p.as_str()),
                "unknown phase {p:?} (imagery, terrain, buildings)"
            );
        }
        ensure!(
            out.repairs.is_empty() || out.phases == ["imagery"],
            "--repair-tile runs the imagery phase only"
        );
        if let Some(policy) = &out.on_failure {
            crate::failures::Policy::parse(policy)?;
        }
        Ok(out)
    }

    /// The terminal UI runs only for a real download on a terminal.
    pub(crate) fn interactive(&self, terminal: bool, ci: bool) -> bool {
        terminal && !ci && !self.non_interactive && !self.test && self.repairs.is_empty()
    }

    /// The worker arguments of one phase.
    pub(crate) fn phase_args(&self, phase: &str) -> Vec<String> {
        let mut out: Vec<String> = if self.test {
            vec!["--test".into()]
        } else {
            Vec::new()
        };
        match phase {
            "terrain" => out.push("--terrain".into()),
            "buildings" => out.push("--buildings".into()),
            _ => out.extend(
                self.repairs
                    .iter()
                    .flat_map(|t| ["--repair-tile".to_owned(), t.clone()]),
            ),
        }
        out
    }
}

pub(crate) async fn run(raw: Vec<String>) -> Result<i32> {
    let args = Args::parse(raw)?;
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let ci = std::env::var_os("CI").is_some() || std::env::var_os("MAP_PROGRESS_PLAIN").is_some();
    if args.interactive(terminal, ci) {
        app::run(args).await
    } else {
        plain(args).await
    }
}

/// The phases' environment: this process's, plus the session's choices.
pub(crate) fn base_env(args: &Args) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.remove("MAP_EVENTS");
    env.insert("MAP_SESSION_PHASES".into(), args.phases.join(","));
    if let Some(policy) = &args.on_failure {
        env.insert("MAP_ON_FAILURE".into(), policy.clone());
    }
    env
}

/// The dataset directory the phases write, for the header.
pub(crate) fn dataset_label(env: &BTreeMap<String, String>) -> String {
    let profile = env
        .get("MAP_PROFILE")
        .and_then(|p| crate::profile::Profile::parse(p).ok())
        .unwrap_or(crate::profile::Profile::GroundStation);
    let region = env
        .get("MAP_REGION")
        .cloned()
        .unwrap_or_else(|| profile.default_region().to_owned());
    let mut label = format!("backend/data/maps/{region}");
    if let Some(path) = env.get("MAP_BUNDLE_PATH").filter(|p| !p.trim().is_empty()) {
        label.push_str(&format!(" (imagery bundle {path})"));
    }
    label
}

/// The selectable regions with their zoom 9-17 tile counts, for the picker.
pub(crate) fn pick_items(selected: &str) -> Vec<state::PickItem> {
    const LABELS: [(&str, &str); 3] = [
        ("urrg", "URRG launch field (Potter, NY)"),
        ("ub", "UB campus (Buffalo, NY)"),
        ("midland", "Midland, TX (city, airport, launch site)"),
    ];
    crate::profile::SELECTABLE_REGIONS
        .iter()
        .map(|(name, boxes)| {
            let tiles = (crate::BASE_COVERAGE_MAX_ZOOM + 1..=crate::DEFAULT_MAX_ZOOM)
                .map(|z| {
                    let at: Vec<_> = boxes
                        .iter()
                        .copied()
                        .filter(|b| {
                            z <= crate::profile::MIDLAND_CITY_MAX_ZOOM
                                || *b != crate::profile::MIDLAND_BOUNDS
                        })
                        .collect();
                    crate::plan::coords_for(&at, z).len() as u64
                })
                .sum();
            state::PickItem {
                name: (*name).to_owned(),
                label: LABELS
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or(*name, |(_, l)| *l)
                    .to_owned(),
                tiles,
                chosen: selected
                    .split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case(name)),
            }
        })
        .collect()
}

pub(crate) fn exe() -> Result<PathBuf> {
    std::env::current_exe().context("cannot find the map_downloader binary to run the phases")
}

// ------------------------------------------------------------ plain output

/// `MAP_PROGRESS_PLAN` for phase `index`: every phase's planned and pending
/// units plus the seconds per unit measured for phases already finished, so
/// each phase's plain lines carry the overall numbers (crate::progress).
pub(crate) fn progress_plan(
    plan: &Value,
    names: &[String],
    index: usize,
    measured: &HashMap<String, f64>,
) -> String {
    let phases: Vec<Value> = names
        .iter()
        .map(|name| {
            let entry = plan.get(name).cloned().unwrap_or(Value::Null);
            json!({
                "name": name,
                "unit": entry.get("unit").and_then(Value::as_str).unwrap_or("tiles"),
                "planned": entry.get("planned").and_then(Value::as_u64).unwrap_or(0),
                "pending": entry.get("pending").and_then(Value::as_u64).unwrap_or(0),
                "seconds_per_unit": measured.get(name),
            })
        })
        .collect();
    json!({"index": index, "phases": phases}).to_string()
}

pub(crate) fn describe_plan(plan: &Value, names: &[String]) -> String {
    let n = |name: &str, key: &str| {
        plan.get(name)
            .and_then(|e| e.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let parts: Vec<String> = names
        .iter()
        .map(|name| {
            let unit = plan
                .get(name)
                .and_then(|e| e.get("unit"))
                .and_then(Value::as_str)
                .unwrap_or("tiles");
            format!(
                "{name} {} {unit} ({} already saved)",
                crate::progress::count_text(n(name, "planned")),
                crate::progress::count_text(n(name, "planned").saturating_sub(n(name, "pending")))
            )
        })
        .collect();
    let total: u64 = names.iter().map(|name| n(name, "planned")).sum();
    let done: u64 = names
        .iter()
        .map(|name| n(name, "planned").saturating_sub(n(name, "pending")))
        .sum();
    format!(
        "Overall plan: {}; {}/{} done",
        parts.join("; "),
        crate::progress::count_text(done),
        crate::progress::count_text(total)
    )
}

pub(crate) fn parse_plan(stdout: &str) -> Option<Value> {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(protocol::PLAN_PREFIX))
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_object)
}

async fn fetch_plan(env: &BTreeMap<String, String>) -> Option<Value> {
    println!("Scanning existing map data for the overall progress (map_downloader --plan) ...");
    let mut command = tokio::process::Command::new(exe().ok()?);
    command
        .arg("--plan")
        .env_clear()
        .envs(env)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(PLAN_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            parse_plan(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(_) => {
            println!("Planning failed; downloading without the combined overall view.");
            None
        }
        Err(_) => {
            println!(
                "Planning took over {} s; downloading without the combined overall view (each phase still shows its own totals).",
                PLAN_TIMEOUT.as_secs()
            );
            None
        }
    }
}

/// Runs the phases one after another with plain output (no terminal UI).
async fn plain(args: Args) -> Result<i32> {
    let env = base_env(&args);
    // Ctrl-C reaches the running phase too (same process group); it stops
    // admitting work and commits, so wait for it instead of dying first.
    tokio::spawn(async {
        while tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "\nWaiting for the downloader to commit and stop (Ctrl-C again inside it quits at once)..."
            );
        }
    });
    let plan = if args.phases.len() > 1 && !args.test && args.repairs.is_empty() {
        let plan = fetch_plan(&env).await;
        if let Some(plan) = &plan {
            println!("{}", describe_plan(plan, &args.phases));
        }
        plan
    } else {
        None
    };
    let mut measured = HashMap::new();
    let mut incomplete = false;
    for (index, name) in args.phases.iter().enumerate() {
        let phase_args = args.phase_args(name);
        let mut command = tokio::process::Command::new(exe()?);
        command.args(&phase_args).env_clear().envs(&env);
        if let Some(plan) = &plan {
            command.env(
                "MAP_PROGRESS_PLAN",
                progress_plan(plan, &args.phases, index, &measured),
            );
        }
        println!("Running: map_downloader {}", phase_args.join(" "));
        let started = Instant::now();
        let code = command
            .status()
            .await
            .context("running map_downloader")?
            .code()
            .unwrap_or(130);
        match code {
            0 => {}
            crate::failures::EXIT_INCOMPLETE => incomplete = true,
            130 => {
                eprintln!("Map download stopped; committed data is kept. Run again to resume.");
                return Ok(130);
            }
            other => {
                eprintln!("Map downloader exited with error (phase {name}, exit {other}).");
                return Ok(other);
            }
        }
        let pending = plan
            .as_ref()
            .and_then(|p| p.get(name))
            .and_then(|e| e.get("pending"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if pending > 0 {
            measured.insert(
                name.clone(),
                started.elapsed().as_secs_f64() / pending as f64,
            );
        }
    }
    if incomplete {
        eprintln!(
            "Some items were skipped (--on-failure skip); everything else is saved. Run again to fetch them."
        );
        return Ok(crate::failures::EXIT_INCOMPLETE);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: &[&str]) -> Result<Args> {
        Args::parse(raw.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn session_arguments_pick_phases_and_modes() {
        let a = args(&[]).unwrap();
        assert_eq!(a.phases, ["imagery", "terrain", "buildings"]);
        assert!(a.interactive(true, false));
        assert!(!a.interactive(false, false));
        assert!(!a.interactive(true, true));
        let a = args(&[
            "--phases",
            "imagery,buildings",
            "--non-interactive",
            "--on-failure",
            "skip",
        ])
        .unwrap();
        assert_eq!(a.phases, ["imagery", "buildings"]);
        assert!(!a.interactive(true, false));
        assert_eq!(a.phase_args("buildings"), ["--buildings"]);
        let a = args(&["--test"]).unwrap();
        assert!(!a.interactive(true, false));
        assert_eq!(a.phase_args("terrain"), ["--test", "--terrain"]);
        let a = args(&["--phases", "imagery", "--repair-tile", "1/0/0"]).unwrap();
        assert_eq!(a.phase_args("imagery"), ["--repair-tile", "1/0/0"]);
        assert!(!a.interactive(true, false));
        for bad in [
            vec!["--phases", "roads"],
            vec!["--on-failure", "later"],
            vec!["--repair-tile", "1/0/0"],
            vec!["--what"],
        ] {
            assert!(args(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_plain_run_passes_the_whole_plan_to_each_phase() {
        let plan = json!({
            "imagery": {"unit": "tiles", "planned": 100, "pending": 40},
            "terrain": {"unit": "tiles", "planned": 50, "pending": 50},
            "buildings": {"unit": "chunks", "planned": 10, "pending": 0},
        });
        let names: Vec<String> = ["imagery", "terrain", "buildings"]
            .map(String::from)
            .to_vec();
        let mut measured = HashMap::new();
        let first: Value =
            serde_json::from_str(&progress_plan(&plan, &names, 0, &measured)).unwrap();
        assert_eq!(
            first["phases"][0],
            json!({"name": "imagery", "unit": "tiles", "planned": 100, "pending": 40, "seconds_per_unit": null})
        );
        measured.insert("imagery".to_owned(), 0.2);
        let second =
            crate::progress::RunPlan::parse(&progress_plan(&plan, &names, 1, &measured)).unwrap();
        assert_eq!(second.index, 1);
        assert_eq!(second.phases[0].seconds_per_unit, Some(0.2));
        assert_eq!(second.phases[2].unit, "chunks");
        assert_eq!(
            describe_plan(&plan, &["imagery".into(), "buildings".into()]),
            "Overall plan: imagery 100 tiles (60 already saved); buildings 10 chunks (10 already saved); 70/110 done"
        );
        let out = "Planning...\nMAP_PLAN_JSON {\"imagery\":{\"unit\":\"tiles\",\"planned\":5,\"pending\":1}}\n";
        assert_eq!(
            parse_plan(out),
            Some(json!({"imagery": {"unit": "tiles", "planned": 5, "pending": 1}}))
        );
        assert_eq!(parse_plan("MAP_PLAN_JSON {broken"), None);
        assert_eq!(parse_plan(""), None);
    }

    #[test]
    fn the_picker_counts_each_regions_tiles() {
        let items = pick_items("ub");
        assert_eq!(
            items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["urrg", "ub", "midland"]
        );
        assert!(items[1].chosen && !items[0].chosen);
        // The counts download_map.py's picker used to show.
        assert_eq!(
            items.iter().map(|i| i.tiles).collect::<Vec<_>>(),
            [12_474, 7_246, 12_807]
        );
    }

    #[test]
    fn the_header_names_the_dataset() {
        let mut env = BTreeMap::new();
        assert_eq!(dataset_label(&env), "backend/data/maps/north_america");
        env.insert("MAP_PROFILE".into(), "rrls".into());
        assert_eq!(dataset_label(&env), "backend/data/maps/rrls");
        env.insert("MAP_BUNDLE_PATH".into(), "/tmp/x.sqlite3".into());
        assert!(dataset_label(&env).ends_with("(imagery bundle /tmp/x.sqlite3)"));
    }
}
