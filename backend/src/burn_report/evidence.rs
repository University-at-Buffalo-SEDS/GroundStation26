//! Evidence for the KG1000 reading screen: the burn report of recorded fires,
//! with every KG1000 reading the report left out and why. Run by
//! `scripts/burn_outlier_evidence.py`, which builds this file into each
//! compared version; it holds no data and reads the recordings read-only.
//!
//! `BURN_EVIDENCE_PATHS`: recordings separated by `;` (a capture folder with
//! its `manifest.json`, or a station recording `.db`). `BURN_EVIDENCE_OUT`:
//! the folder the JSON goes to. `BURN_EVIDENCE_DUMP=1` also writes each
//! fire's load-cell and pressure channels as CSV (s from ignition). The
//! marks of unreliable readings are the shipped fire archive seeds' (a
//! station applies its own archive's).
use super::merge::{Channel, Sample};
use super::*;

#[derive(Serialize)]
struct Drop {
    t_s: f64,
    value: f64,
    reason: String,
}

// evidence-screen-begin
/// The KG1000 readings the report leaves out of `window` (s from ignition,
/// kg; the readings the report hands to the thrust extraction), with the
/// fire's marks of unreliable readings (`t0`: the ignition reference).
fn screen(inputs: &Inputs, t0: i64, window: &[(f64, f64, Option<f64>)]) -> Vec<Drop> {
    let raw: Vec<(f64, f64)> = window
        .iter()
        .map(|&(t, v, above)| (t, if above.is_some() { f64::INFINITY } else { v }))
        .collect();
    thrust::screen_kg1000(&raw, &inputs.thrust_config_at(t0))
        .dropped
        .into_iter()
        .map(|(t_s, value, reason)| Drop {
            t_s,
            value,
            reason: reason.to_owned(),
        })
        .collect()
}

fn prepare(inputs: &mut Inputs) {
    inputs.set_station_ratings();
    inputs.marks = crate::fire_archive::shipped_marks();
}

fn rating(inputs: &Inputs, s: &Sample) -> Option<f64> {
    inputs.kg1000_rating(s.source).filter(|r| s.value > *r)
}
// evidence-screen-end

async fn load(path: &Path) -> anyhow::Result<(Inputs, Meta)> {
    let mut inputs = Inputs::default();
    prepare(&mut inputs);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("recording")
        .to_owned();
    let mut meta = Meta {
        id: name.clone(),
        capture_id: None,
        capture_label: name.clone(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    if path.is_dir() {
        let manifest = crate::recording_store::read_manifest(path)
            .ok_or_else(|| anyhow::anyhow!("no manifest in {}", path.display()))?;
        let db = path.join(CAPTURE_FILE);
        if db.exists() {
            read_capture_telemetry(&db, &mut inputs).await?;
        }
        inputs.merge_daq(daq_rows(path, &manifest));
        let (external, role) = external_rows(path, &manifest);
        inputs.kg50_absent_note = external_kg50_note(path, &manifest, &external);
        inputs.merge_external(external, role);
        meta.mode = manifest.station_mode.clone();
    } else {
        read_capture_telemetry(path, &mut inputs).await?;
    }
    Ok((inputs, meta))
}

fn dump(out: &Path, name: &str, inputs: &Inputs, t0: i64) -> anyhow::Result<()> {
    let dir = out.join("channels");
    std::fs::create_dir_all(&dir)?;
    for (channel, key) in [
        (Channel::Kg1000, "kg1000"),
        (Channel::Kg50, "kg50"),
        (Channel::Tank, "tank"),
        (Channel::Chamber, "chamber"),
    ] {
        let mut text = String::from("t_s,value,source\n");
        let mut rows: Vec<&Sample> = inputs
            .series(channel)
            .iter()
            .filter(|s| (s.t_ms - t0).abs() <= 60_000)
            .collect();
        rows.sort_by_key(|s| s.t_ms);
        for s in rows {
            text.push_str(&format!(
                "{:.4},{},{:?}\n",
                (s.t_ms - t0) as f64 / 1000.0,
                s.value,
                s.source
            ));
        }
        std::fs::write(dir.join(format!("{name}.{key}.csv")), text)?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "evidence run: needs BURN_EVIDENCE_PATHS and BURN_EVIDENCE_OUT"]
async fn burn_outlier_evidence() {
    let paths = std::env::var("BURN_EVIDENCE_PATHS").expect("BURN_EVIDENCE_PATHS");
    let out = PathBuf::from(std::env::var("BURN_EVIDENCE_OUT").expect("BURN_EVIDENCE_OUT"));
    let dump_channels = std::env::var("BURN_EVIDENCE_DUMP").is_ok_and(|v| v == "1");
    std::fs::create_dir_all(&out).unwrap();
    for path in paths.split(';').filter(|p| !p.trim().is_empty()) {
        let path = Path::new(path.trim());
        let (inputs, meta) = load(path).await.unwrap();
        let name = meta.id.clone();
        let result = match compute(&inputs, meta) {
            Ok(report) => {
                let t0 = report.ignition_ms;
                let mut window: Vec<(f64, f64, Option<f64>)> = inputs
                    .series(Channel::Kg1000)
                    .iter()
                    .filter(|s| {
                        s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS && s.value.is_finite()
                    })
                    .map(|s| ((s.t_ms - t0) as f64 / 1000.0, s.value, rating(&inputs, s)))
                    .collect();
                window.sort_by(|a, b| a.0.total_cmp(&b.0));
                let end = thrust::Config::default().end_s;
                window.retain(|p| p.0 >= -1.0 && p.0 <= end);
                let drops = screen(&inputs, t0, &window);
                if dump_channels {
                    dump(&out, &name, &inputs, t0).unwrap();
                }
                json!({
                    "path": path.display().to_string(),
                    "ignition_ms": t0,
                    "total_impulse_ns": report.total_impulse_ns,
                    "peak_thrust_n": report.peak_thrust_n,
                    "burn_time_s": report.burn_time_s,
                    "impulse_lower_bound": report.impulse_lower_bound,
                    "flags": report.quality_flags,
                    "kg1000_window_readings": window.len(),
                    "drops": drops,
                })
            }
            Err(error) => json!({"path": path.display().to_string(), "error": error}),
        };
        std::fs::write(
            out.join(format!("{name}.json")),
            serde_json::to_string_pretty(&result).unwrap(),
        )
        .unwrap();
    }
}
