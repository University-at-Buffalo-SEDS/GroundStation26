//! FlightForge as a separate program: `PROGRAM station --data DIR`, one
//! JSON request on its input and one JSON answer on its output, in
//! FlightForge's versioned station API (FlightForge docs/station-api.md).
//!
//! Each run has a timeout, is killed when cancelled or late, and its output
//! is read only up to a limit. Errors name the program by its file name and
//! never quote a motor file: FlightForge's refusals about the request (input,
//! grain, motor name, version) are passed on, cut to a line and without the
//! data folder's path; any other refusal (a motor that does not open or
//! burn, whose reason may quote the motor's option values) is named by its
//! code only.
use super::{BurnQuery, Config, MotorFile, OfferedMotor, program_name};
use crate::burn_report::Predicted;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const API: &str = "flightforge.station";
/// The station API major version this station speaks.
pub const API_VERSION: u64 = 1;
/// The most read of an answer; a longer one is refused and the run killed.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// A describe answers in a few milliseconds; this bounds a hung program.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);
const MESSAGE_CHARS: usize = 300;
/// How long the answer may take to close after the program exited (a
/// process it started may still hold the output open).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Every refusal message starts with this.
pub const REFUSED: &str = "FlightForge refused (";
/// Refusals about the request itself, whose message quotes only what the
/// station sent and the motor's grain names: passed on.
const REQUEST_CODES: &[&str] = &[
    "bad_request",
    "unsupported_version",
    "unknown_motor",
    "unknown_grain",
    "no_grain",
    "input",
];

/// FlightForge's description of itself and its motors.
#[derive(Clone, Debug, PartialEq)]
pub struct Description {
    pub program_version: String,
    /// `program.commit`, when this FlightForge names it.
    pub program_commit: Option<String>,
    pub motors: Vec<OfferedMotor>,
    pub problem: Option<String>,
}

pub(crate) fn request(op: &str) -> Value {
    json!({"api": API, "version": API_VERSION, "op": op})
}

/// `text` without the data folder's path (a message names `motors/NAME/...`).
fn local(cfg: &Config, text: &str) -> String {
    let dir = cfg.data_dir.display().to_string();
    text.replace(&format!("{dir}/"), "")
        .replace(&dir, "the FlightForge data folder")
}

fn cut(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > MESSAGE_CHARS {
        let mut s: String = line.chars().take(MESSAGE_CHARS).collect();
        s.push('…');
        s
    } else {
        line.to_owned()
    }
}

/// Runs FlightForge once with `request` and returns its answer, checked for
/// the API and version, `ok: true`.
pub fn call(
    cfg: &Config,
    request: &Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Value, String> {
    let program = program_name(cfg);
    let mut command = Command::new(&cfg.program);
    // Its own process group, so a kill also stops anything it started.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command
        .arg("station")
        .arg("--data")
        .arg(&cfg.data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // "Text file busy": a process forked elsewhere in the station while the
    // program file was being written still holds it open for a moment.
    let mut tries = 0;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("FlightForge ({program}) could not be started: {e}")),
        }
    };
    let mut stdout = child.stdout.take().expect("piped");
    let (answer_tx, answer_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = (&mut stdout)
            .take(MAX_OUTPUT_BYTES as u64 + 1)
            .read_to_end(&mut out);
        let _ = answer_tx.send((read.is_ok(), out));
    });
    if let Some(mut stdin) = child.stdin.take() {
        // A program that exits without reading its input is judged by its answer.
        let _ = stdin.write_all(request.to_string().as_bytes());
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                kill(&mut child);
                return Err(format!("FlightForge ({program}) could not be watched: {e}"));
            }
        }
        let stop = if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            Some("the run was cancelled".to_owned())
        } else if started.elapsed() >= timeout {
            Some(format!(
                "FlightForge ({program}) did not answer within {timeout:?}"
            ))
        } else {
            None
        };
        if let Some(why) = stop {
            kill(&mut child);
            // The reader ends when the last writer of the pipe is gone; it is not waited for.
            return Err(why);
        }
        std::thread::sleep(POLL);
    };
    // A process the program started may hold its output open after it exited:
    // the answer is waited for a bounded time, then the process group is killed.
    let wait = timeout.saturating_sub(started.elapsed()).max(CLOSE_TIMEOUT);
    let (read_ok, out) = match answer_rx.recv_timeout(wait) {
        Ok(answer) => answer,
        Err(_) => {
            kill_group(child.id());
            return Err(format!(
                "FlightForge ({program}) exited but its output stayed open (a process it started holds it); that process group was killed"
            ));
        }
    };
    if out.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "FlightForge ({program}) answered with more than {} MiB; the answer was discarded",
            MAX_OUTPUT_BYTES / (1024 * 1024)
        ));
    }
    if !read_ok {
        return Err(format!(
            "FlightForge ({program})'s answer could not be read"
        ));
    }
    if !status.success() {
        return Err(format!(
            "FlightForge ({program}) ended with {status} without an answer"
        ));
    }
    let answer: Value = serde_json::from_slice(&out)
        .map_err(|_| format!("FlightForge ({program}) gave an answer that is not JSON"))?;
    if answer["api"] != API {
        return Err(format!(
            "FlightForge ({program}) does not speak the station API ({API})"
        ));
    }
    match answer["version"].as_u64() {
        Some(API_VERSION) => {}
        other => {
            return Err(format!(
                "FlightForge ({program}) speaks station API version {}; this station needs {API_VERSION}. Install a matching FlightForge.",
                other.map_or("unknown".into(), |v| v.to_string())
            ));
        }
    }
    if answer["ok"] != true {
        let code = answer["error"]["code"].as_str().unwrap_or("error");
        let code = cut(code);
        let message = if REQUEST_CODES.contains(&code.as_str()) {
            cut(&local(
                cfg,
                answer["error"]["message"]
                    .as_str()
                    .unwrap_or("no reason given"),
            ))
        } else {
            // The reason may quote the motor's option values: it stays in FlightForge.
            "the motor did not open or burn; run FlightForge's run-motor on it for the reason"
                .to_owned()
        };
        return Err(format!("{REFUSED}{code}): {message}"));
    }
    Ok(answer)
}

/// Kills the program and its process group, and reaps it.
fn kill(child: &mut std::process::Child) {
    kill_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Kills the process group the program led (`process_group(0)`).
fn kill_group(id: u32) {
    #[cfg(not(unix))]
    let _ = id;
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(id) {
        // SAFETY: kill(2) with a negative pid signals the process group the child leads (process_group(0)).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// FlightForge's program version and motors.
pub fn describe(cfg: &Config, cancel: Option<&AtomicBool>) -> Result<Description, String> {
    let timeout = DESCRIBE_TIMEOUT.min(cfg.timeout);
    let a = call(cfg, &request("describe"), timeout, cancel)?;
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let motors = a["motors"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|m| {
                    Some(OfferedMotor {
                        file: MotorFile {
                            name: text(&m["name"])?,
                            sha256: text(&m["identity"]["sha256"]),
                            derived_from: None,
                        },
                        purpose: text(&m["use"]).unwrap_or_default(),
                        grains: m["grains"]
                            .as_array()
                            .map(|g| g.iter().filter_map(|g| text(&g["name"])).collect())
                            .unwrap_or_default(),
                        grain_default: text(&m["grain_default"]),
                        problem: m["problem"].as_str().map(|p| cut(&local(cfg, p))),
                        // Plain labels, when FlightForge names them (`grains[].label`).
                        grain_labels: m["grains"]
                            .as_array()
                            .map(|g| {
                                g.iter()
                                    .filter_map(|g| {
                                        let label =
                                            text(&g["label"]).filter(|l| !l.trim().is_empty())?;
                                        Some((text(&g["name"])?, cut(&label)))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Description {
        program_version: text(&a["program"]["version"]).unwrap_or_else(|| "unknown".into()),
        program_commit: a["program"]["commit"]
            .as_str()
            .and_then(super::short_commit),
        motors,
        problem: a["problem"].as_str().map(|p| cut(&local(cfg, p))),
    })
}

fn curve(v: &Value) -> Vec<[f64; 2]> {
    v.as_array()
        .map(|points| {
            points
                .iter()
                .filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?]))
                .collect()
        })
        .unwrap_or_default()
}

/// One burn of a FlightForge motor with a grain.
pub fn predict_burn(
    cfg: &Config,
    motor: &str,
    grain: &str,
    q: &BurnQuery,
    cancel: Option<&AtomicBool>,
) -> Result<Predicted, String> {
    let mut r = request("predict_burn");
    r["motor"] = json!(motor);
    r["grain"] = json!(grain);
    r["fill_kg"] = json!(q.fill_kg);
    r["tank_c"] = json!(q.tank_c);
    r["supercharge_psig"] = json!(q.supercharge_psig);
    r["ambient_pa"] = json!(q.ambient_pa);
    let a = call(cfg, &r, cfg.timeout, cancel)?;
    let number = |v: &Value, what: &str| {
        v.as_f64()
            .filter(|x| x.is_finite())
            .ok_or_else(|| format!("FlightForge's answer has no {what}"))
    };
    let s = &a["summary"];
    if a["grain"] != grain {
        return Err(format!(
            "FlightForge burned grain {} instead of {grain}",
            a["grain"].as_str().unwrap_or("unknown")
        ));
    }
    Ok(Predicted {
        model: format!(
            "flightforge {}",
            a["program"]["version"].as_str().unwrap_or("unknown")
        ),
        grain: grain.into(),
        fill_kg: q.fill_kg,
        tank_c: q.tank_c,
        impulse_ns: number(&s["impulse_ns"], "impulse")?,
        burn_time_s: number(&s["burn_time_s"], "burn time")?,
        peak_thrust_n: number(&s["peak_thrust_n"], "peak thrust")?,
        curve: curve(&a["curve"]),
        tank_curve: curve(&a["tank_curve"]),
        chamber_curve: curve(&a["chamber_curve"]),
        liquid_burn_s: a["liquid_burn_s"].as_f64(),
        vapor_burn_s: a["vapor_burn_s"].as_f64(),
        transition_s: a["transition_s"].as_f64(),
        motor_file: Some(MotorFile {
            name: motor.into(),
            sha256: a["motor"]["identity"]["sha256"].as_str().map(str::to_owned),
            derived_from: None,
        }),
        ..Predicted::default()
    })
}
