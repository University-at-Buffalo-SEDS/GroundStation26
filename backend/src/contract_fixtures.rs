//! Cross-repo contract fixtures.
//!
//! Serializes real backend HTTP responses and websocket frames, produced by
//! the actual handlers and types, into `backend/tests/contract-fixtures/`.
//! The UI (Seds-Ground-Station-Frontend) decodes the same files with its own
//! types, so a JSON shape change on either side fails a test instead of
//! shipping (for example the station mode challenge without `"version": 2`).
//!
//! The test fails when a checked-in fixture differs from what the backend now
//! produces. After an intended change, regenerate and commit the files:
//!
//! ```text
//! GS_UPDATE_CONTRACT_FIXTURES=1 cargo test -p groundstation_backend contract_fixtures
//! ```
//!
//! then copy them into the UI's snapshot (see `docs/backend/contract-fixtures.md`).
//!
//! The fixtures are those of a station without the private motor data files
//! (docs/motor-data.md), whether or not this machine has them: the test runs
//! itself again without them (`motor_data_tests::without_data`). The two examples that
//! show the physics motor (`planning::motor_fixtures`) keep their checked-in values
//! there; they are checked, and rewritten, only where the files are.
//!
//! Values that change from run to run (random tickets, boot epochs, clock
//! readings, process-wide counters) are replaced by fixed placeholders of the
//! same JSON type; everything else is exactly what the backend sent.
use crate::recording_export::tests::{TestDirectory, export_state};
use crate::runtime_mode::test_support::thread_mode;
use crate::state::AppState;
use crate::station_mode::Mode;
use crate::station_mode_switch::{Config, RestartSignal, Switch};
use crate::web::{AlertDto, WsOutMsg};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

#[path = "contract_fixtures_sd.rs"]
pub(crate) mod sd;

mod device_pairing;
mod flightforge;
mod htfp;
mod launch_weather;
mod obs_program_keys;
mod oscillation;
mod planning;
mod pushed;
mod replay;
mod reports;
mod station;
mod station_pairing;
mod watch_labels;
use device_pairing::*;
use flightforge::*;
use htfp::*;
use launch_weather::*;
use oscillation::*;
use planning::*;
use pushed::*;
use replay::*;
use reports::*;
use station::*;
use station_pairing::*;
use watch_labels::*;

const UPDATE_ENV: &str = "GS_UPDATE_CONTRACT_FIXTURES";
/// Fixed clock reading used for alert events in the fixtures.
const T0: i64 = 1_767_225_600_000;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("contract-fixtures")
}

const LIVE_PREDICTION: &str = "live-prediction/status";
const GROUND_TEST_RUN: &str = "sim/run-ground-test";

/// A checked-in fixture's value.
fn tracked(name: &str) -> Value {
    let path = fixture_dir().join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Collects fixtures by relative path, then checks or rewrites them all.
#[derive(Default)]
struct Fixtures(BTreeMap<String, Value>);
impl Fixtures {
    fn add(&mut self, name: &str, value: Value) {
        assert!(
            self.0.insert(format!("{name}.json"), value).is_none(),
            "duplicate fixture {name}"
        );
    }
    fn finish(self) {
        let dir = fixture_dir();
        let update = std::env::var(UPDATE_ENV).as_deref() == Ok("1");
        let mut stale = Vec::new();
        for (name, value) in &self.0 {
            let text = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
            let path = dir.join(name);
            if update {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                    std::fs::write(&path, text).unwrap();
                }
            } else if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                stale.push(format!("{name} differs from the backend's current output"));
            }
        }
        for file in json_files(&dir) {
            if !self.0.contains_key(&file) {
                if update {
                    std::fs::remove_file(dir.join(&file)).unwrap();
                } else {
                    stale.push(format!("{file} is no longer produced by the backend"));
                }
            }
        }
        assert!(
            stale.is_empty(),
            "contract fixtures are stale:\n  {}\nRegenerate with `{UPDATE_ENV}=1 cargo test -p groundstation_backend contract_fixtures`, \
             review the diff, then refresh the UI snapshot (docs/backend/contract-fixtures.md).",
            stale.join("\n  ")
        );
    }
}

fn json_files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().is_some_and(|e| e == "json") {
                let relative = path.strip_prefix(root).unwrap();
                out.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Replaces every occurrence of each volatile text (whole value or inside a
/// longer string) with its placeholder.
fn replace_text(value: &mut Value, pairs: &[(String, &str)]) {
    match value {
        Value::String(text) => {
            for (from, to) in pairs {
                if !from.is_empty() && text.contains(from.as_str()) {
                    *text = text.replace(from.as_str(), to);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| replace_text(v, pairs)),
        Value::Object(map) => map.values_mut().for_each(|v| replace_text(v, pairs)),
        _ => {}
    }
}

/// Replaces the value of every field named in `keys` (at any depth) with a
/// fixed value of the same JSON type. Null stays null.
fn pin_fields(value: &mut Value, keys: &[&str]) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| pin_fields(v, keys)),
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                if keys.contains(&key.as_str()) {
                    match field {
                        Value::Number(n) if n.is_f64() => *field = json!(1.0),
                        Value::Number(_) => *field = json!(1),
                        // Keep the format the UI validates (hex ids, base64).
                        Value::String(text) => {
                            *field = if !text.is_empty()
                                && text
                                    .bytes()
                                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                            {
                                json!("a5".repeat(text.len()).split_at(text.len()).0)
                            } else if key.ends_with("_b64") {
                                json!("Zml4dHVyZQ==")
                            } else {
                                json!(format!("fixture-{key}"))
                            }
                        }
                        Value::Bool(_) | Value::Null => {}
                        other => pin_fields(other, keys),
                    }
                } else {
                    pin_fields(field, keys);
                }
            }
        }
        _ => {}
    }
}

/// Users and signed-in sessions shared by every fixture request.
pub(crate) async fn station(root: &Path) -> Arc<AppState> {
    let state = export_state(root, false).await;
    std::fs::write(
        root.join("auth.json"),
        json!({"users":[
            {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true},
             "command_access":{"allowed_commands":["Abort","StationMode"]}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"isolation","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true},
             "command_access":{"allowed_commands":["ValveSelfTest"]}}
        ]})
        .to_string(),
    )
    .unwrap();
    for name in ["administrator", "operator", "viewer", "isolation"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,0,9999999999999)")
            .bind(crate::auth::session_row_key(&format!("{name}-token")))
            .bind(name)
            .execute(&state.auth_db)
            .await
            .unwrap();
    }
    state
}

pub(crate) async fn call(
    app: axum::Router,
    method: &str,
    path: &str,
    user: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(user) = user {
        request = request.header("Authorization", format!("Bearer {user}-token"));
    }
    if body.is_some() {
        request = request.header("Content-Type", "application/json");
    }
    let request = request
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 22)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        panic!(
            "{method} {path} returned non-JSON {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, value)
}

async fn get_ok(app: &axum::Router, path: &str, user: Option<&str>) -> Value {
    let (status, value) = call(app.clone(), "GET", path, user, None).await;
    assert_eq!(status, StatusCode::OK, "GET {path}: {value}");
    value
}
