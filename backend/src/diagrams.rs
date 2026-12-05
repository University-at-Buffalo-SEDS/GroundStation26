//! Live diagram topologies (docs/live-diagrams.md). The declarative files in
//! `backend/layout/diagrams/*.json` (or `GS_DIAGRAMS_DIR`) give one combined
//! view per station mode (`flight`, `test_fire`, `ground_test`) plus the
//! network overview; the layout's `live_diagrams` picks the view for each
//! mode. The dashboard draws them and derives valve/flow state itself.
//! Editing a file changes the drawing on the next page load, without
//! rebuilding the client.
//!
//! `GET /api/diagrams` (ViewData): `{"diagrams":[topology…],"errors":[{file,error}]}`.
//! A file that fails the structural check here is reported, not served; the
//! client validates fully again and falls back to its bundled copy.
use crate::auth::Permission;
use crate::state::AppState;
use crate::web::authorize_headers;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const PATH: &str = "/api/diagrams";
const SCHEMA: u64 = 1;
const MAX_FILE_BYTES: u64 = 512 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_diagrams))
}

pub fn diagrams_dir() -> PathBuf {
    std::env::var_os("GS_DIAGRAMS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("layout/diagrams"))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct FileError {
    pub file: String,
    pub error: String,
}

#[derive(Serialize, Debug, Default)]
pub struct Reply {
    pub diagrams: Vec<Value>,
    pub errors: Vec<FileError>,
}

fn ids<'a>(value: &'a Value, list: &str) -> Vec<&'a str> {
    value[list]
        .as_array()
        .map(|items| items.iter().filter_map(|i| i["id"].as_str()).collect())
        .unwrap_or_default()
}

/// The structural rules the station can check without the client's renderer:
/// schema, id = file stem, unique ids, and every reference resolving.
pub fn check(stem: &str, value: &Value) -> Result<(), String> {
    if value["schema"].as_u64() != Some(SCHEMA) {
        return Err(format!("schema must be {SCHEMA}"));
    }
    if value["id"].as_str() != Some(stem) {
        return Err(format!("id must equal the file name `{stem}`"));
    }
    if value["title"].as_str().is_none_or(|t| t.trim().is_empty()) {
        return Err("title is required".into());
    }
    let mut seen = BTreeSet::new();
    for list in ["fluids", "frames", "nodes", "valves", "edges", "readings"] {
        for id in ids(value, list) {
            if !seen.insert(id) {
                return Err(format!("duplicate id `{id}`"));
            }
        }
    }
    let nodes: BTreeSet<&str> = ids(value, "nodes").into_iter().collect();
    let valves: BTreeSet<&str> = ids(value, "valves").into_iter().collect();
    for edge in value["edges"].as_array().into_iter().flatten() {
        let id = edge["id"].as_str().unwrap_or("?");
        for end in ["from", "to"] {
            let node = edge[end].as_str().unwrap_or("");
            if !nodes.contains(node) {
                return Err(format!("edge `{id}`: unknown node `{node}`"));
            }
        }
        for valve in edge["through"].as_array().into_iter().flatten() {
            let valve = valve.as_str().unwrap_or("");
            if !valves.contains(valve) {
                return Err(format!("edge `{id}`: unknown valve `{valve}`"));
            }
        }
        if edge["points"].as_array().is_none_or(|p| p.len() < 2) {
            return Err(format!("edge `{id}`: needs at least two points"));
        }
    }
    Ok(())
}

/// Appends `item` to `view[list]` unless its id is taken; true if added.
fn push_new(view: &mut Value, list: &str, item: &Value, taken: &mut BTreeSet<String>) -> bool {
    let id = item["id"].as_str().unwrap_or_default();
    if !taken.insert(id.to_string()) {
        return false;
    }
    if !view[list].is_array() {
        view[list] = Value::Array(Vec::new());
    }
    view[list].as_array_mut().is_some_and(|out| {
        out.push(item.clone());
        true
    })
}

pub fn load(dir: &Path) -> Reply {
    let mut reply = Reply::default();
    let mut views: Vec<(String, Value)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return reply;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    for path in files {
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = path
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parsed = std::fs::metadata(&path)
            .map_err(|e| e.to_string())
            .and_then(|m| {
                if m.len() > MAX_FILE_BYTES {
                    Err("file too large".into())
                } else {
                    Ok(())
                }
            })
            .and_then(|()| std::fs::read(&path).map_err(|e| e.to_string()))
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string()))
            .map(|mut value| {
                crate::layout::canonicalize_legacy_type_names(&mut value);
                value
            })
            .and_then(|value| check(&stem, &value).map(|()| value))
            .map(|mut value| {
                apply_station_parameters(&mut value, &crate::station_parameters::current());
                value
            });
        match parsed {
            Ok(value) => views.push((file, value)),
            Err(error) => reply.errors.push(FileError { file, error }),
        }
    }
    reply.errors.extend(expand_includes(&mut views));
    reply.diagrams = views.into_iter().map(|(_, value)| value).collect();
    reply
}

/// `include`: a view takes whole frames of another view rather than
/// repeating them (the ground test's AV bay and station side come from
/// `flight`). Each `{"view": ID, "frames": [FRAME, …]}` copies, from that
/// view, the named frames, every node, valve and reading whose `x, y` lies
/// in one of them, and every edge that touches a copied node once both its
/// ends and its valves exist. An id the including view has itself is kept
/// and not copied (a frame with the same id relabels the copied area). The
/// source view must not include others. The station serves the expanded
/// view without `include`, so every client and the programme draw the same.
pub fn expand_includes(views: &mut Vec<(String, Value)>) -> Vec<FileError> {
    let sources: Vec<Value> = views.iter().map(|(_, v)| v.clone()).collect();
    let mut errors = Vec::new();
    views.retain_mut(|(file, view)| {
        let Some(include) = view.as_object_mut().and_then(|o| o.remove("include")) else {
            return true;
        };
        let stem = view["id"].as_str().unwrap_or_default().to_string();
        match include_from(view, &include, &sources).and_then(|()| check(&stem, view)) {
            Ok(()) => true,
            Err(error) => {
                errors.push(FileError {
                    file: file.clone(),
                    error,
                });
                false
            }
        }
    });
    errors
}

fn include_from(view: &mut Value, include: &Value, sources: &[Value]) -> Result<(), String> {
    let items = include.as_array().ok_or("include must be a list")?;
    for item in items {
        let from = item["view"].as_str().ok_or("include: `view` is required")?;
        let source = sources
            .iter()
            .find(|s| s["id"].as_str() == Some(from))
            .ok_or_else(|| format!("include: unknown view `{from}`"))?;
        if source.get("include").is_some() {
            return Err(format!("include: `{from}` includes other views itself"));
        }
        let names = item["frames"]
            .as_array()
            .filter(|f| !f.is_empty())
            .ok_or("include: `frames` must name at least one frame")?;
        let mut frames = Vec::new();
        for name in names {
            let name = name.as_str().unwrap_or_default();
            let frame = source["frames"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|f| f["id"].as_str() == Some(name))
                .ok_or_else(|| format!("include: `{from}` has no frame `{name}`"))?;
            frames.push(frame.clone());
        }
        let num = |v: &Value, k: &str| v[k].as_f64().unwrap_or(f64::NAN);
        let inside = |item: &Value| {
            let (x, y) = (num(item, "x"), num(item, "y"));
            frames.iter().any(|f| {
                x >= num(f, "x")
                    && x <= num(f, "x") + num(f, "w")
                    && y >= num(f, "y")
                    && y <= num(f, "y") + num(f, "h")
            })
        };
        let mut taken: BTreeSet<String> =
            ["fluids", "frames", "nodes", "valves", "edges", "readings"]
                .iter()
                .flat_map(|list| ids(view, list))
                .map(str::to_owned)
                .collect();
        for frame in &frames {
            push_new(view, "frames", frame, &mut taken);
        }
        let mut copied_nodes = BTreeSet::new();
        for list in ["nodes", "valves", "readings"] {
            for item in source[list].as_array().into_iter().flatten() {
                if inside(item) && push_new(view, list, item, &mut taken) && list == "nodes" {
                    copied_nodes.insert(item["id"].as_str().unwrap_or_default().to_string());
                }
            }
        }
        let nodes: BTreeSet<String> = ids(view, "nodes").into_iter().map(str::to_owned).collect();
        let valves: BTreeSet<String> = ids(view, "valves").into_iter().map(str::to_owned).collect();
        for edge in source["edges"].as_array().into_iter().flatten() {
            let end = |k: &str| edge[k].as_str().unwrap_or_default().to_string();
            let (a, b) = (end("from"), end("to"));
            let through_ok = edge["through"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|v| v.as_str().is_some_and(|v| valves.contains(v)));
            if (copied_nodes.contains(&a) || copied_nodes.contains(&b))
                && nodes.contains(&a)
                && nodes.contains(&b)
                && through_ok
            {
                push_new(view, "edges", edge, &mut taken);
            }
        }
    }
    Ok(())
}

/// Fills in the equipment values set in Settings (station_parameters): the
/// N2 and N2O regulators' drawn pressure and set-pressure sublabels and the
/// N2 bottle's sublabel. A regulator is never drawn above its bottle (the
/// N2 bottle pressure; the N2O bottle's drawn vapour pressure). Nodes a
/// file does not have are left alone.
pub fn apply_station_parameters(value: &mut Value, values: &crate::station_parameters::Values) {
    use crate::station_parameters::{N2_BOTTLE_PSI, N2_REGULATOR_SET_PSI, N2O_REGULATOR_SET_PSI};
    let Some(nodes) = value["nodes"].as_array_mut() else {
        return;
    };
    let constant = |nodes: &[Value], id: &str| {
        nodes
            .iter()
            .find(|n| n["id"].as_str() == Some(id))
            .and_then(|n| n["pressure"]["constant"].as_f64())
    };
    let n2o_bottle = constant(nodes, "n2o_bottle");
    let n2_set = values.get(N2_REGULATOR_SET_PSI);
    let n2o_set = values.get(N2O_REGULATOR_SET_PSI);
    for node in nodes.iter_mut() {
        match node["id"].as_str() {
            Some("n2_bottle") => {
                node["sublabel"] = format!("≈{} psi", values.get(N2_BOTTLE_PSI)).into();
            }
            Some("n2_reg") => {
                node["sublabel"] = format!("set ≈{n2_set} psi").into();
                node["pressure"] = serde_json::json!({
                    "constant": crate::station_parameters::n2_supply_psi(values),
                    "assumed": true
                });
            }
            Some("n2o_reg") => {
                node["sublabel"] = format!("set ≈{n2o_set} psi").into();
                node["pressure"] = serde_json::json!({
                    "constant": n2o_bottle.map_or(n2o_set, |bottle| n2o_set.min(bottle)),
                    "assumed": true
                });
            }
            _ => {}
        }
    }
}

async fn get_diagrams(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let dir = diagrams_dir();
    let reply = tokio::task::spawn_blocking(move || load(&dir))
        .await
        .unwrap_or_default();
    Json(reply).into_response()
}

/// Data types the shipped diagrams read, refreshed at most every 10 s.
fn referenced_types() -> BTreeSet<String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, BTreeSet<String>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    if let Some((at, types)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(10)
    {
        return types.clone();
    }
    let mut types = BTreeSet::new();
    fn walk(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(t)) = map.get("telemetry") {
                    out.insert(t.clone());
                }
                map.values().for_each(|v| walk(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    for diagram in load(&diagrams_dir()).diagrams {
        walk(&diagram, &mut types);
    }
    *cache = Some((Instant::now(), types.clone()));
    types
}

/// The built-in view for a station mode, used when the layout's
/// `live_diagrams` does not name one: flight (fill system and the vehicle on
/// the pad) in normal, HITL and testing; the test stand in test fire; the
/// stand and the rocket on the ground in an integrated ground test.
pub fn default_view(mode: crate::station_mode::Mode) -> &'static str {
    use crate::station_mode::Mode;
    match mode {
        Mode::Normal | Mode::Hitl | Mode::Testing => "flight",
        Mode::TestFire => "test_fire",
        Mode::IntegratedGroundTest => "ground_test",
    }
}

/// The per-system views the mode views replaced; a saved programme scene
/// naming one still shows its successor.
pub fn legacy_view(id: &str) -> Option<&'static str> {
    match id {
        "fill" | "av_bay" => Some("flight"),
        "stand" => Some("ground_test"),
        _ => None,
    }
}

/// "diagram-flight" -> the `flight` topology; "diagram-mode" -> the view of
/// the mode the station presents now (its layout's `live_diagram`).
pub fn scene_topology(scene: &str) -> Option<Value> {
    let id = scene.strip_prefix("diagram-")?;
    let id = if id == "mode" {
        crate::layout::load_layout()
            .ok()
            .and_then(|l| l.live_diagram)?
    } else {
        id.to_string()
    };
    let diagrams = load(&diagrams_dir()).diagrams;
    let find = |id: &str| {
        diagrams
            .iter()
            .find(|d| d["id"].as_str() == Some(id))
            .cloned()
    };
    find(&id).or_else(|| legacy_view(&id).and_then(find))
}

pub fn is_scene(scene: &str) -> bool {
    scene.strip_prefix("diagram-").is_some_and(|id| {
        (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Drogue/main text, the same rule as the dashboard
/// (frontend `live_diagrams::pyro_text`): deployment from the FC phase, armed
/// from the network flight state, DRY-RUN from the ground-test report.
pub fn pyro_text(
    main: bool,
    flight_state: &str,
    fc_phase: Option<&str>,
    dry_run: Option<bool>,
) -> String {
    let phase = fc_phase.unwrap_or("");
    let fired_phases: &[&str] = if main {
        &["Reef", "Landed", "Recovery"]
    } else {
        &["Descent", "Reef", "Landed", "Recovery"]
    };
    let base = if fired_phases.iter().any(|p| phase.contains(p)) {
        format!(
            "Fired (FC phase {})",
            phase.trim_end_matches(" (SIMULATED)")
        )
    } else if matches!(
        flight_state,
        "Launch" | "Ascent" | "Coast" | "Apogee" | "Descent" | "InFlight" | "Reefing"
    ) {
        "Armed by the FC in flight".into()
    } else {
        "Safe (FC arms after Launch)".into()
    };
    if dry_run == Some(true) {
        format!("{base} · DRY-RUN")
    } else {
        base
    }
}

/// The diagram inputs captured into each programme snapshot (only while a
/// diagram scene is selected), so the audience diagram is delayed exactly
/// like the video: latest rows of the referenced types with their age, board
/// freshness, valve controls (confirmed and requested) and station statuses.
pub fn program_inputs(app: &AppState, now: u64) -> Value {
    let types = referenced_types();
    let mut rows: Vec<Value> = Vec::new();
    {
        let mut seen = BTreeSet::new();
        let cache = app.recent_telemetry_cache.lock().unwrap();
        for row in cache.iter().rev() {
            let Some(age) = u64::try_from(row.timestamp_ms)
                .ok()
                .and_then(|at| now.checked_sub(at))
            else {
                continue;
            };
            if age > 120_000 {
                break;
            }
            if types.contains(&row.data_type)
                && seen.insert((row.data_type.clone(), row.sender_id.clone()))
            {
                let mut entry = serde_json::json!({"t": row.data_type, "s": row.sender_id, "v": row.values, "age_ms": age});
                // ADC over range: value i is null in "v" and bit i set here
                // (same masks as TelemetryRow over_range/over_range_low).
                if row.over_range != 0 {
                    entry["over_range"] = row.over_range.into();
                    if row.over_range_low != 0 {
                        entry["over_range_low"] = row.over_range_low.into();
                    }
                }
                rows.push(entry);
            }
        }
    }
    let boards: Vec<Value> = app
        .board_status_snapshot(now)
        .boards
        .iter()
        .map(|b| serde_json::json!({"s": b.sender_id, "seen": b.seen, "age_ms": b.age_ms}))
        .collect();
    let controls: Vec<Value> = app
        .action_policy_snapshot()
        .controls
        .iter()
        .filter(|c| c.actuated.is_some() || c.requested.is_some() || c.progress.is_some())
        .map(|c| {
            let running = c.progress.as_ref().is_some_and(|p| {
                matches!(serde_json::to_value(&p.state).ok().and_then(|v| v.as_str().map(str::to_owned)).as_deref(), Some("starting" | "running"))
            });
            serde_json::json!({"cmd": c.cmd, "actuated": c.actuated, "requested": c.requested, "running": running})
        })
        .collect();
    let wire = crate::web::FlightStateWire::new(*app.state.lock().unwrap(), app);
    let network = format!("{:?}", wire.state);
    let fc_phase = wire.fc_phase.as_ref().map(|p| {
        if wire.simulated {
            format!("{} (SIMULATED)", p.label)
        } else {
            p.label.clone()
        }
    });
    let igt = app.igt.status();
    let igt_active = igt.igt_active;
    let dry = |main: bool| {
        (igt.supported && igt_active).then_some(if main {
            igt.main_dry_run
        } else {
            igt.drogue_dry_run
        })
    };
    let estimator = app.fc_estimator.snapshot();
    let provenance = if crate::raw_stream::station_simulated() {
        "SIMULATED".to_string()
    } else if igt_active && app.igt.simulated() {
        "IGT: FC flight data SIMULATED (replay)".into()
    } else if igt_active {
        "IGT: live fill and stand".into()
    } else {
        "Live".into()
    };
    let graph = app.network_topology_snapshot(now);
    // Link health as the snapshot judged it; the programme is delayed, so
    // it shows the state of its moment rather than re-ageing it.
    let links: serde_json::Map<String, Value> = graph
        .link_health
        .iter()
        .map(|l| {
            (
                l.id.clone(),
                serde_json::json!({"state": l.state, "summary": l.summary, "age_ms": l.age_ms}),
            )
        })
        .collect();
    let topology: serde_json::Map<String, Value> = graph
        .nodes
        .iter()
        .filter_map(|n| {
            let sender = n.sender_id.clone()?;
            Some((sender, serde_json::json!({"online": n.status != crate::types::NetworkTopologyStatus::Offline, "age_ms": n.age_ms})))
        })
        .collect();
    serde_json::json!({
        "rows": rows,
        "boards": boards,
        "controls": controls,
        "status": {
            "igt": igt_active,
            "flight_state": wire.label,
            "fill_phase": wire.fill_phase_label,
            "fc_phase": fc_phase,
            "estimator": (!estimator.label.is_empty()).then(|| estimator.label.trim_start_matches("FC estimator: ").to_string()),
            "estimator_rate_hz": estimator.rate_hz.map(|r| format!("{r:.0} cycles/s")),
            "igt_mode": igt_active.then(|| format!("{} · {}", igt.fc_mode.label(), if igt.live_pyro { "LIVE PYRO" } else { "pyro DRY-RUN" })),
            "pyro_drogue": pyro_text(false, &network, fc_phase.as_deref(), dry(false)),
            "pyro_main": pyro_text(true, &network, fc_phase.as_deref(), dry(true)),
            "fc_sd": igt.sd_ready.map(|ready| if ready { "Ready" } else if igt.sd_retry_pending { "Not ready (retry pending)" } else { "Not ready" }),
            "provenance": provenance,
            "topology": topology,
            "links": links,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_names_and_pyro_text() {
        assert!(is_scene("diagram-fill") && is_scene("diagram-av_bay"));
        assert!(!is_scene("diagram-") && !is_scene("diagram-../x") && !is_scene("fill"));
        assert_eq!(
            scene_topology("diagram-test_fire").unwrap()["id"],
            "test_fire"
        );
        // Saved scenes of the old per-system set show their successors.
        assert_eq!(
            scene_topology("diagram-stand").unwrap()["id"],
            "ground_test"
        );
        assert_eq!(scene_topology("diagram-fill").unwrap()["id"], "flight");
        assert_eq!(scene_topology("diagram-av_bay").unwrap()["id"], "flight");
        // "mode" follows the station's mode.
        let mode = crate::layout::load_layout().unwrap().live_diagram.unwrap();
        assert_eq!(scene_topology("diagram-mode").unwrap()["id"], mode.as_str());
        assert!(scene_topology("diagram-missing").is_none());
        assert_eq!(
            pyro_text(false, "Fill", None, None),
            "Safe (FC arms after Launch)"
        );
        assert_eq!(
            pyro_text(true, "InFlight", Some("Reefing (SIMULATED)"), Some(true)),
            "Fired (FC phase Reefing) · DRY-RUN"
        );
        assert!(referenced_types().contains("VALVE_STATE"));
    }

    #[tokio::test]
    async fn program_inputs_carry_the_latest_referenced_rows_with_ages_and_statuses() {
        let state = crate::state::tests::test_app_state().await;
        let now = crate::telemetry_task::get_current_timestamp_ms();
        for (data_type, at) in [
            ("VALVE_STATE", now - 3_000),
            ("VALVE_STATE", now - 1_000),
            ("NOT_IN_A_DIAGRAM", now),
        ] {
            state.cache_recent_telemetry(crate::types::TelemetryRow {
                timestamp_ms: at as i64,
                data_type: data_type.into(),
                sender_id: "VB".into(),
                values: vec![Some(1.0), Some(0.0)],
                over_range: 0,
                over_range_low: 0,
            });
        }
        // An over-range chamber PT reaches the diagram as OVR, not a number.
        state.cache_recent_telemetry(crate::types::TelemetryRow::marked(
            now as i64 - 500,
            "COMBUSTION_CHAMBER_PRESSURE".into(),
            "DAQ".into(),
            vec![Some(f32::INFINITY)],
        ));
        let inputs = program_inputs(&state, now);
        let rows = inputs["rows"].as_array().unwrap();
        let chamber = rows
            .iter()
            .find(|r| r["t"] == "COMBUSTION_CHAMBER_PRESSURE")
            .expect("chamber row");
        assert_eq!(
            (chamber["v"].clone(), chamber["over_range"].clone()),
            (serde_json::json!([null]), serde_json::json!(1))
        );
        assert!(chamber.get("over_range_low").is_none());
        let rows: Vec<_> = rows
            .iter()
            .filter(|r| r["t"] != "COMBUSTION_CHAMBER_PRESSURE")
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["t"], "VALVE_STATE");
        assert_eq!(rows[0]["age_ms"], 1_000, "the newest row wins");
        for key in [
            "flight_state",
            "pyro_drogue",
            "pyro_main",
            "provenance",
            "topology",
            "links",
        ] {
            assert!(!inputs["status"][key].is_null(), "{key}");
        }
        // Every link the station judges, with its state and summary.
        for id in ["fill", "av_bay", "rrls", "rrls_relay"] {
            let link = &inputs["status"]["links"][id];
            assert!(
                link["state"].is_string() && link["summary"].is_string(),
                "{id}: {link}"
            );
        }
        // The integrated ground test status follows the station mode.
        assert_eq!(inputs["status"]["igt"], crate::igt::igt_active(&state));
    }

    #[test]
    fn shipped_topologies_load_without_errors() {
        let reply = load(&diagrams_dir());
        assert!(reply.errors.is_empty(), "{:?}", reply.errors);
        let ids: Vec<&str> = reply
            .diagrams
            .iter()
            .filter_map(|d| d["id"].as_str())
            .collect();
        assert_eq!(ids, ["flight", "ground_test", "network", "test_fire"]);
    }

    /// One view per mode. Test fire: the fill system and the motor on the
    /// stand (KG50, KG1000, chamber PT), no AV bay. Flight: the fill system
    /// with the KG50 under the motor and the vehicle's AV bay, no KG1000 or
    /// chamber PT. The ground test: the stand plus the vehicle side.
    #[test]
    fn mode_views_carry_their_systems() {
        let reply = load(&diagrams_dir());
        let view = |id: &str| {
            reply
                .diagrams
                .iter()
                .find(|d| d["id"] == id)
                .unwrap()
                .clone()
        };
        let all_ids = |v: &Value| -> BTreeSet<String> {
            ["nodes", "valves", "edges", "readings"]
                .iter()
                .flat_map(|l| ids(v, l))
                .map(str::to_owned)
                .collect()
        };
        let types = |v: &Value| -> BTreeSet<String> {
            v["readings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|r| r["value"]["telemetry"].as_str().map(str::to_owned))
                .collect()
        };
        let (flight, test_fire, ground) = (view("flight"), view("test_fire"), view("ground_test"));
        for v in [&flight, &test_fire, &ground] {
            for id in [
                "tank",
                "qd",
                "nitrogen",
                "nitrous",
                "vent",
                "dump",
                "main",
                "fill_line",
                "tank_pt",
                "fill_mass",
                "kg50",
            ] {
                assert!(all_ids(v).contains(id), "{}: {id}", v["id"]);
            }
            assert_eq!(
                v["valves"], flight["valves"],
                "{}: the same valves",
                v["id"]
            );
        }
        let tf = all_ids(&test_fire);
        assert!(
            ["kg1000", "chamber_pt", "thrust"]
                .iter()
                .all(|id| tf.contains(*id))
        );
        assert!(
            ["fc", "pb", "rf", "av_can"]
                .iter()
                .all(|id| !tf.contains(*id)),
            "no AV bay on the stand"
        );
        assert!(types(&test_fire).is_superset(&BTreeSet::from([
            "LOADCELL_WEIGHT_KG".into(),
            "LOADCELL_50_WEIGHT_KG".into(),
            "COMBUSTION_CHAMBER_PRESSURE".into()
        ])));
        let fl = all_ids(&flight);
        assert!(
            [
                "fc",
                "pb",
                "rf",
                "av_can",
                "rf_gs",
                "pyro_drogue",
                "motor_kg50"
            ]
            .iter()
            .all(|id| fl.contains(*id))
        );
        assert!(
            !types(&flight).contains("LOADCELL_WEIGHT_KG")
                && !types(&flight).contains("COMBUSTION_CHAMBER_PRESSURE")
        );
        assert!(
            tf.iter().all(|id| all_ids(&ground).contains(id)),
            "the ground test keeps the stand"
        );
        // The rocket is drawn in and out of a ground test; only in one is it
        // labelled SIMULATED (the station's IGT flag picks the frame).
        let rockets: Vec<&Value> = ground["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["vehicle"].is_object())
            .collect();
        assert_eq!(rockets.len(), 2);
        for rocket in rockets {
            let simulated = rocket["label"].as_str().unwrap().contains("SIMULATED");
            assert_eq!(rocket["when"], if simulated { "igt" } else { "not_igt" });
        }
    }

    /// The ground test shows the same vehicle side as the flight view: its
    /// AV bay and station frames come from `flight` (`include`), element for
    /// element with the same bindings, and are shown in and out of IGT.
    #[test]
    fn the_ground_test_takes_the_vehicle_side_from_the_flight_view() {
        let reply = load(&diagrams_dir());
        let view = |id: &str| reply.diagrams.iter().find(|d| d["id"] == id).unwrap();
        let (flight, ground) = (view("flight"), view("ground_test"));
        assert!(ground.get("include").is_none(), "served expanded");
        let raw: Value = serde_json::from_slice(
            &std::fs::read(diagrams_dir().join("ground_test.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            raw["include"],
            serde_json::json!([{"view": "flight", "frames": ["bay", "station"]}])
        );
        for (list, id) in [
            ("nodes", "fc"),
            ("nodes", "imu"),
            ("nodes", "baro"),
            ("nodes", "gps"),
            ("nodes", "drogue"),
            ("nodes", "main_chute"),
            ("nodes", "av_can"),
            ("nodes", "pb"),
            ("nodes", "rf"),
            ("nodes", "gs"),
            ("edges", "imu_fc"),
            ("edges", "gps_rf"),
            ("edges", "rf_gs"),
            ("edges", "gs_fill"),
            ("readings", "accel_x"),
            ("readings", "baro_alt"),
            ("readings", "gps_sats"),
            ("readings", "estimator"),
            ("readings", "pyro_drogue"),
            ("readings", "pb_v"),
            ("readings", "av_bay_link"),
        ] {
            let find = |v: &Value| {
                v[list]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| i["id"] == id)
                    .cloned()
            };
            let got = find(ground).unwrap_or_else(|| panic!("ground_test: {list} {id}"));
            assert_eq!(Some(got.clone()), find(flight), "{id}: as in flight");
            assert!(got.get("when").is_none(), "{id}: shown in and out of IGT");
        }
        // Its own elements win: the stand's fill system and the bay label.
        let frame = |id: &str| {
            ground["frames"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["id"] == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(frame("bay")["label"], "Rocket: AV bay");
        assert_eq!(frame("station")["label"], "Ground station and radio");
        assert!(ids(ground, "nodes").contains(&"kg1000"));
    }

    #[test]
    fn include_takes_frames_and_reports_broken_references() {
        let source = serde_json::json!({
            "schema": 1, "id": "a", "title": "A",
            "frames": [{"id": "f", "label": "F", "x": 0, "y": 0, "w": 100, "h": 100}],
            "nodes": [
                {"id": "n1", "x": 10, "y": 10}, {"id": "n2", "x": 50, "y": 50},
                {"id": "out", "x": 500, "y": 500}, {"id": "own", "x": 20, "y": 20}
            ],
            "edges": [
                {"id": "e1", "from": "n1", "to": "n2", "points": [[0, 0], [1, 1]]},
                {"id": "e2", "from": "n1", "to": "out", "points": [[0, 0], [1, 1]]},
                {"id": "e3", "from": "own", "to": "n2", "points": [[0, 0], [1, 1]]}
            ],
            "readings": [{"id": "r", "x": 5, "y": 95}, {"id": "far", "x": 101, "y": 5}]
        });
        let view = |include: Value| {
            serde_json::json!({
                "schema": 1, "id": "b", "title": "B", "include": include,
                "nodes": [{"id": "own", "label": "mine", "x": 900, "y": 900}]
            })
        };
        let mut views = vec![
            ("a.json".to_string(), source.clone()),
            (
                "b.json".to_string(),
                view(serde_json::json!([{"view": "a", "frames": ["f"]}])),
            ),
        ];
        assert!(expand_includes(&mut views).is_empty());
        let b = &views[1].1;
        assert!(b.get("include").is_none());
        let all = |list: &str| ids(b, list).join(",");
        assert_eq!(all("frames"), "f");
        assert_eq!(all("nodes"), "own,n1,n2", "own kept, `out` outside");
        assert_eq!(all("edges"), "e1,e3", "e2 ends outside");
        assert_eq!(all("readings"), "r");
        assert_eq!(b["nodes"][0]["label"], "mine");
        for (include, error) in [
            (
                serde_json::json!([{"view": "x", "frames": ["f"]}]),
                "unknown view `x`",
            ),
            (
                serde_json::json!([{"view": "a", "frames": ["g"]}]),
                "has no frame `g`",
            ),
            (
                serde_json::json!([{"view": "a", "frames": []}]),
                "at least one frame",
            ),
        ] {
            let mut views = vec![
                ("a.json".to_string(), source.clone()),
                ("b.json".to_string(), view(include)),
            ];
            let errors = expand_includes(&mut views);
            assert_eq!(views.len(), 1, "the broken view is not served");
            assert!(errors[0].error.contains(error), "{errors:?}");
            assert_eq!(errors[0].file, "b.json");
        }
        let mut nested = source.clone();
        nested["include"] = serde_json::json!([]);
        let mut views = vec![
            ("a.json".to_string(), nested),
            (
                "b.json".to_string(),
                view(serde_json::json!([{"view": "a", "frames": ["f"]}])),
            ),
        ];
        let errors = expand_includes(&mut views);
        assert!(
            errors[0].error.contains("includes other views itself"),
            "{errors:?}"
        );
    }

    /// The flight view's AV bay draws what the FC actually has: its own
    /// IMU and barometer (SPI), GPS from the RF board over the AV CAN bus,
    /// and no magnetometer.
    #[test]
    fn flight_view_draws_the_fc_inputs() {
        let reply = load(&diagrams_dir());
        let view = |id: &str| reply.diagrams.iter().find(|d| d["id"] == id).unwrap();
        let find = |v: &Value, list: &str, id: &str| {
            v[list]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("{}: {list} {id}", v["id"]))
        };
        let flight = view("flight");
        let text = flight.to_string().to_lowercase();
        assert!(!text.contains("magnetometer") || text.contains("no magnetometer"));
        assert!(!ids(flight, "nodes").contains(&"mag"));
        for edge in ["imu_fc", "baro_fc", "gps_rf"] {
            assert_eq!(find(flight, "edges", edge)["kind"], "spi", "{edge}");
        }
        assert_eq!(find(flight, "edges", "gps_rf")["to"], "rf");
        for reading in ["gps_lat", "gps_lon", "gps_sats", "gps_state"] {
            assert_eq!(
                find(flight, "readings", reading)["value"]["sender"],
                "RF",
                "{reading}"
            );
        }
    }

    /// Every view shows the station's links (`link_health.rs`), the RRLS
    /// from link health rather than its topology node.
    #[test]
    fn every_view_shows_the_station_links() {
        let reply = load(&diagrams_dir());
        let view = |id: &str| reply.diagrams.iter().find(|d| d["id"] == id).unwrap();
        let status = |v: &Value| -> BTreeSet<String> {
            let mut out = BTreeSet::new();
            let mut walk = vec![v.clone()];
            while let Some(item) = walk.pop() {
                match item {
                    Value::Object(map) => {
                        if let Some(Value::String(key)) = map.get("status") {
                            out.insert(key.clone());
                        }
                        walk.extend(map.into_iter().map(|(_, v)| v));
                    }
                    Value::Array(items) => walk.extend(items),
                    _ => {}
                }
            }
            out
        };
        for (id, links) in [
            ("flight", &["fill", "av_bay", "rrls", "rrls_relay"][..]),
            ("network", &["fill", "av_bay", "rrls", "rrls_relay"][..]),
            ("test_fire", &["fill"][..]),
            ("ground_test", &["fill", "av_bay", "rrls", "rrls_relay"][..]),
        ] {
            let used = status(view(id));
            for link in links {
                assert!(used.contains(&format!("link:{link}")), "{id}: link:{link}");
            }
            assert!(
                !used.contains("topology:RRLS"),
                "{id}: RRLS from link health"
            );
        }
    }

    #[test]
    fn broken_references_and_mismatched_ids_are_reported_not_served() {
        let dir = std::env::temp_dir().join(format!("gs26-diagrams-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fill: Value =
            serde_json::from_slice(&std::fs::read(diagrams_dir().join("flight.json")).unwrap())
                .unwrap();
        let mut broken = fill.clone();
        broken["edges"][0]["through"] = serde_json::json!(["nope"]);
        std::fs::write(
            dir.join("flight.json"),
            serde_json::to_vec(&broken).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("renamed.json"), serde_json::to_vec(&fill).unwrap()).unwrap();
        std::fs::write(dir.join("garbage.json"), b"{").unwrap();
        let reply = load(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(reply.diagrams.is_empty());
        let errors: Vec<&str> = reply.errors.iter().map(|e| e.error.as_str()).collect();
        assert_eq!(reply.errors.len(), 3, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("unknown valve `nope`")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("id must equal the file name `renamed`"))
        );
    }
}
