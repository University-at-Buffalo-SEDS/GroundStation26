//! Synthetic data in temporary folders only.
use super::*;
use crate::fire_archive::{FireRecord, Review};
use serde_json::json;

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp(tag: &str) -> Temp {
    let dir = std::env::temp_dir().join(format!(
        "seds-data-delete-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Temp(std::fs::canonicalize(&dir).unwrap())
}

fn ctx(root: &Path) -> Ctx {
    Ctx {
        root: root.to_path_buf(),
        active_db: None,
    }
}

fn item(kind: &str, id: &str) -> ItemRef {
    ItemRef {
        kind: kind.into(),
        id: id.into(),
    }
}

/// The engine's delete with a test administrator for the audit.
fn execute(c: &Ctx, items: &[ItemRef], flags: Flags) -> Vec<Plan> {
    super::execute(
        c,
        items,
        flags,
        &Who {
            user: "administrator".into(),
            device: "test".into(),
            at_ms: 1,
        },
    )
}

const ALL: Flags = Flags {
    protected: true,
    accepted_fire: true,
};

/// A saved capture folder with a manifest and a recording; returns its id.
fn capture(root: &Path, kind: &str, folder: &str, provenance: &str) -> (String, PathBuf) {
    let dir = root
        .join("recordings")
        .join("events")
        .join(kind)
        .join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    let id = format!("event.{kind}.{folder}.db");
    let manifest = json!({
        "format": "gs26.capture", "version": 1, "id": id, "event_type": kind,
        "title": "T", "label": "Synthetic", "event_start_ms": 1, "event_end_ms": 2,
        "window_start_ms": 0, "window_end_ms": 3, "pre_roll_s": 0, "post_roll_s": 0,
        "station_mode": "testing", "provenance": provenance, "simulated": false,
        "versions": {}, "operator": null, "result": null, "rows": {},
        "data_from_ms": null, "data_to_ms": null, "pre_roll_truncated": false,
        "source_segments": [], "saved_at_ms": 3, "details": {}, "board_sd": []
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(dir.join("recording.db"), vec![0u8; 4096]).unwrap();
    (id, dir)
}

fn fire_record(root: &Path, r: &FireRecord) {
    let dir = root.join("fire_archive").join(&r.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fire.json"), serde_json::to_vec(r).unwrap()).unwrap();
    std::fs::write(dir.join("thrust.csv"), "t_s,thrust_n\n0,0\n1,1000\n").unwrap();
}

fn fire(id: &str, impulse: f64, status: &str) -> FireRecord {
    FireRecord {
        id: id.into(),
        label: "Test fire".into(),
        date: id[..10].into(),
        source: "burn_report".into(),
        fill_kg: Some(2.0),
        impulse_ns: Some(impulse),
        peak_thrust_n: Some(impulse / 3.0),
        review: Review {
            status: status.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn preview_lists_every_file_and_link_and_removes_nothing() {
    let t = temp("preview");
    let (id, dir) = capture(&t.0, "hitl", "2031-01-02_run", "hardware");
    std::fs::write(dir.join("burn_report.json"), "{}").unwrap();
    std::fs::write(dir.join("burn_thrust.csv"), "t_s,n\n").unwrap();
    std::fs::write(dir.join("recording.csv"), "a,b\n").unwrap();
    std::fs::write(dir.join("daq_resolved.db"), "x").unwrap();
    std::fs::create_dir_all(dir.join("board_sd/DAQ")).unwrap();
    std::fs::write(dir.join("board_sd/DAQ/LAUNCH_0001.CSV"), "1,2\n").unwrap();
    let plan = plan_item(&ctx(&t.0), &item(RECORDING, &id), Flags::default());
    assert!(plan.found);
    assert_eq!(plan.status, "needs_confirmation", "{plan:?}");
    assert_eq!(plan.needs, ["protected"]);
    assert!(
        plan.protected_reason
            .as_deref()
            .unwrap()
            .contains("fire capture")
    );
    let whats: Vec<(&str, &str)> = plan
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.what))
        .collect();
    for (path, what) in [
        (
            "recordings/events/hitl/2031-01-02_run/recording.db",
            "recording",
        ),
        (
            "recordings/events/hitl/2031-01-02_run/manifest.json",
            "manifest",
        ),
        (
            "recordings/events/hitl/2031-01-02_run/burn_report.json",
            "burn_report",
        ),
        (
            "recordings/events/hitl/2031-01-02_run/burn_thrust.csv",
            "burn_report",
        ),
        ("recordings/events/hitl/2031-01-02_run/recording.csv", "csv"),
        (
            "recordings/events/hitl/2031-01-02_run/daq_resolved.db",
            "attachment",
        ),
        (
            "recordings/events/hitl/2031-01-02_run/board_sd/DAQ/LAUNCH_0001.CSV",
            "board_sd",
        ),
    ] {
        assert!(whats.contains(&(path, what)), "{path} {what}: {whats:?}");
    }
    assert_eq!(plan.files.len(), 7);
    assert_eq!(plan.bytes, plan.files.iter().map(|f| f.bytes).sum::<u64>());
    assert!(plan.bytes >= 4096);
    let kinds: Vec<&str> = plan.linked.iter().map(|l| l.kind).collect();
    assert!(
        kinds.contains(&"burn_report") && kinds.contains(&"board_sd"),
        "{kinds:?}"
    );
    // Preview removed nothing.
    assert!(dir.join("recording.db").exists() && dir.join("board_sd/DAQ/LAUNCH_0001.CSV").exists());
}

#[test]
fn protected_captures_need_the_flag_and_plain_ones_do_not() {
    let t = temp("protected");
    let (manual, manual_dir) = capture(&t.0, "manual", "2031-01-03_last5", "hardware");
    let (fill, fill_dir) = capture(&t.0, "fill", "2031-01-03_fill", "hardware");
    let out = execute(
        &ctx(&t.0),
        &[item(RECORDING, &manual), item(RECORDING, &fill)],
        Flags::default(),
    );
    assert_eq!(out[0].status, "needs_confirmation");
    assert!(
        out[0]
            .protected_reason
            .as_deref()
            .unwrap()
            .contains("Save last 5 minutes")
    );
    assert_eq!(out[1].status, "deleted");
    assert!(manual_dir.exists() && !fill_dir.exists());
    let out = execute(
        &ctx(&t.0),
        &[item(RECORDING, &manual)],
        Flags {
            protected: true,
            accepted_fire: false,
        },
    );
    assert_eq!(out[0].status, "deleted");
    assert!(!manual_dir.exists());
}

#[test]
fn the_fit_fire_capture_needs_its_flag_and_its_record_stays_real() {
    let t = temp("fitcapture");
    let (id, dir) = capture(&t.0, "launch", "2031-01-04_fire", "hardware");
    std::fs::write(dir.join("burn_report.json"), "{}").unwrap();
    // Saved simulated by an older station; the capture says hardware.
    let mut r = fire("2031-01-04_120000_launch", 3000.0, "accepted");
    r.simulated = true;
    r.burn_report_id = Some("launch.2031-01-04_fire".into());
    r.capture_id = Some(id.clone());
    fire_record(&t.0, &r);
    assert!(crate::fire_archive::get(&t.0, &r.id).unwrap().in_fit);
    let flags = Flags {
        protected: true,
        accepted_fire: false,
    };
    let plan = plan_item(&ctx(&t.0), &item(RECORDING, &id), flags);
    assert_eq!(plan.needs, ["accepted_fire"]);
    assert!(plan.consequence.as_deref().unwrap().contains("motor model"));
    let kept = plan
        .linked
        .iter()
        .find(|l| l.kind == "fire_archive")
        .unwrap();
    assert_eq!((kept.id.as_str(), kept.action), (r.id.as_str(), "kept"));
    assert_eq!(
        execute(&ctx(&t.0), &[item(RECORDING, &id)], flags)[0].status,
        "needs_confirmation"
    );
    assert!(dir.exists());
    assert_eq!(
        execute(&ctx(&t.0), &[item(RECORDING, &id)], ALL)[0].status,
        "deleted"
    );
    assert!(!dir.exists());
    // The record stands alone: stored real, still in the fit.
    let after = crate::fire_archive::get(&t.0, &r.id).unwrap();
    assert!(!after.simulated && after.in_fit);
}

#[test]
fn nothing_outside_the_data_folders_is_ever_touched() {
    let t = temp("traversal");
    let outside = temp("outside");
    let sentinel = outside.0.join("keep.db");
    std::fs::write(&sentinel, "keep").unwrap();
    let root = t.0.join("data");
    std::fs::create_dir_all(root.join("recordings/events/launch")).unwrap();
    std::fs::create_dir_all(root.join("sim_runs")).unwrap();
    std::fs::create_dir_all(root.join("fire_archive")).unwrap();
    // A capture folder and a fire record that are links to the outside folder.
    std::fs::write(outside.0.join("manifest.json"), "{}").unwrap();
    std::fs::write(outside.0.join("recording.db"), "x").unwrap();
    std::fs::write(outside.0.join("fire.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&outside.0, root.join("recordings/events/launch/linked")).unwrap();
    std::os::unix::fs::symlink(&outside.0, root.join("fire_archive/linked")).unwrap();
    std::os::unix::fs::symlink(&sentinel, root.join("groundstation_recording_1.db")).unwrap();
    std::os::unix::fs::symlink(&sentinel, root.join("sim_runs/sim-1-0000abcd.json")).unwrap();
    let attempts = [
        item(RECORDING, "../../keep.db"),
        item(RECORDING, "/etc/passwd"),
        item(RECORDING, "event.launch.linked.db"),
        item(RECORDING, "event.launch....db"),
        item(RECORDING, "event.launch.linked.recording.db"),
        item(RECORDING, "groundstation_recording_../../x.db"),
        item(RECORDING, "groundstation_recording_1.db"),
        item(RECORDING, "event.launch.%2e%2e.db"),
        item(SIM_RUN, "sim-1-0000abcd"),
        item(SIM_RUN, "../sim-1-0000abcd"),
        item(SIM_RUN, "sim-1-../../x"),
        item(FIRE, "linked"),
        item(FIRE, "../outside"),
        item(FIRE, ".."),
        item(FIRE, ""),
        item("file", "/etc/passwd"),
        item(FLIGHTFORGE_RUN, "anything"),
    ];
    let out = execute(&ctx(&root), &attempts, ALL);
    for p in &out {
        assert!(
            matches!(p.status, "refused" | "not_found"),
            "{} {}: {}",
            p.kind,
            p.id,
            p.status
        );
        assert!(p.files.is_empty(), "{}: {:?}", p.id, p.files);
    }
    assert!(sentinel.exists());
    for name in ["manifest.json", "recording.db", "fire.json"] {
        assert!(outside.0.join(name).exists(), "{name}");
    }
    // A data folder that is itself a link elsewhere is not followed either.
    let linked_root = temp("linkedroot");
    std::fs::create_dir_all(linked_root.0.join("data/recordings")).unwrap();
    std::os::unix::fs::symlink(&outside.0, linked_root.0.join("data/recordings/events")).unwrap();
    std::fs::create_dir_all(outside.0.join("launch/x")).unwrap();
    std::fs::write(outside.0.join("launch/x/manifest.json"), "{}").unwrap();
    let p = plan_item(
        &ctx(&linked_root.0.join("data")),
        &item(RECORDING, "event.launch.x.db"),
        ALL,
    );
    assert_eq!(p.status, "not_found");
}

#[test]
fn never_what_is_being_written() {
    let t = temp("busy");
    // A capture still being saved: a partial file and no manifest.
    let saving = t.0.join("recordings/events/fill/2031-01-05_saving");
    std::fs::create_dir_all(&saving).unwrap();
    std::fs::write(saving.join("recording.partial.db"), "x").unwrap();
    // A saved capture with an open journal.
    let (open, open_dir) = capture(&t.0, "fill", "2031-01-05_open", "hardware");
    std::fs::write(open_dir.join("recording.db-wal"), "x").unwrap();
    // A board file being written into a capture.
    let (sd, sd_dir) = capture(&t.0, "fill", "2031-01-05_sd", "hardware");
    std::fs::create_dir_all(sd_dir.join("board_sd/DAQ")).unwrap();
    std::fs::write(sd_dir.join("board_sd/DAQ/LAUNCH.CSV.partial"), "x").unwrap();
    // The legacy file the DB actor writes, and a rolling segment.
    let legacy = t.0.join("groundstation_recording_2031-01-05.db");
    std::fs::write(&legacy, "x").unwrap();
    let segment =
        t.0.join("recordings/rolling/segment_2031-01-05_00-00-00_000.db");
    std::fs::create_dir_all(segment.parent().unwrap()).unwrap();
    std::fs::write(&segment, "x").unwrap();
    let c = Ctx {
        root: t.0.clone(),
        active_db: Some(legacy.clone()),
    };
    let out = execute(
        &c,
        &[
            item(RECORDING, "event.fill.2031-01-05_saving.db"),
            item(RECORDING, &open),
            item(RECORDING, &sd),
            item(RECORDING, "groundstation_recording_2031-01-05.db"),
            item(RECORDING, "rolling.segment_2031-01-05_00-00-00_000.db"),
        ],
        ALL,
    );
    for p in &out {
        assert_eq!(p.status, "refused", "{}: {:?}", p.id, p.refusal);
    }
    assert!(out[0].refusal.as_deref().unwrap().contains("being saved"));
    assert!(
        out[3]
            .refusal
            .as_deref()
            .unwrap()
            .contains("being written now")
    );
    assert!(out[4].refusal.as_deref().unwrap().contains("ring budget"));
    assert!(
        saving.exists()
            && open_dir.exists()
            && sd_dir.exists()
            && legacy.exists()
            && segment.exists()
    );
    // Not active any more: the legacy file and its CSV go together.
    std::fs::write(legacy.with_extension("csv"), "a\n").unwrap();
    let out = execute(
        &ctx(&t.0),
        &[item(RECORDING, "groundstation_recording_2031-01-05.db")],
        Flags::default(),
    );
    assert_eq!(out[0].status, "deleted");
    assert_eq!(out[0].files.len(), 2);
    assert!(!legacy.exists() && !legacy.with_extension("csv").exists());
}

#[test]
fn fire_records_no_burn_freely_the_fit_fire_with_its_consequence_and_never_back() {
    let t = temp("fire");
    let none = fire("2031-02-01_010101_hitl", 0.0, "rejected");
    let older = fire("2031-02-02_010101_hitl", 3000.0, "accepted");
    let newest = fire("2031-02-03_010101_hitl", 3200.0, "accepted");
    for r in [&none, &older, &newest] {
        fire_record(&t.0, r);
    }
    // Every real record is protected, a no-burn record too.
    let p = plan_item(&ctx(&t.0), &item(FIRE, &none.id), Flags::default());
    assert_eq!(p.needs, ["protected"], "{p:?}");
    assert!(p.protected && !p.accepted_fire);
    let p = plan_item(&ctx(&t.0), &item(FIRE, &newest.id), Flags::default());
    assert_eq!(p.needs, ["protected", "accepted_fire"]);
    let consequence = p.consequence.unwrap();
    assert!(
        consequence.contains("next accepted fire") && consequence.contains("2031-02-02"),
        "{consequence}"
    );
    let files: Vec<&str> = p.files.iter().map(|f| f.what).collect();
    assert_eq!(files, ["fire_record", "trace"]);
    let out = execute(
        &ctx(&t.0),
        &[
            item(FIRE, &none.id),
            item(FIRE, &newest.id),
            item(FIRE, &none.id),
        ],
        ALL,
    );
    assert_eq!(out.len(), 2, "a repeated item is handled once");
    assert!(out.iter().all(|p| p.status == "deleted"), "{out:?}");
    // The last fit fire: the consequence says the planner has no fitted motor left.
    let p = plan_item(&ctx(&t.0), &item(FIRE, &older.id), Flags::default());
    assert!(p.consequence.unwrap().contains("only accepted fire"));
    // A deleted seed is not written back; a recompute does not add a deleted record back.
    let seeds = crate::fire_archive::ensure_seeded(&t.0).unwrap();
    assert!(seeds > 0);
    let seed = "2026-11-16_static_fire";
    assert_eq!(
        execute(&ctx(&t.0), &[item(FIRE, seed)], ALL)[0].status,
        "deleted"
    );
    assert_eq!(crate::fire_archive::ensure_seeded(&t.0).unwrap(), 0);
    assert!(crate::fire_archive::get(&t.0, seed).is_none());
    let mut gone = fire("2031-02-04_010101_hitl", 3000.0, "pending");
    gone.burn_report_id = Some("hitl.2031-02-04_run".into());
    fire_record(&t.0, &gone);
    assert_eq!(
        execute(&ctx(&t.0), &[item(FIRE, &gone.id)], ALL)[0].status,
        "deleted"
    );
    assert!(crate::fire_archive::delete::burn_report_deleted(
        &t.0,
        "hitl.2031-02-04_run"
    ));
}

#[test]
fn sim_runs_pinned_need_the_flag() {
    let t = temp("sim");
    let dir = t.0.join("sim_runs");
    std::fs::create_dir_all(&dir).unwrap();
    for (id, pinned) in [("sim-100-0000aaaa", true), ("sim-101-0000bbbb", false)] {
        let doc = json!({"id": id, "name": format!("Run {id}"), "pinned": pinned, "created_ms": 1});
        std::fs::write(dir.join(format!("{id}.json")), doc.to_string()).unwrap();
        std::fs::write(dir.join(format!("{id}.meta.json")), doc.to_string()).unwrap();
    }
    let out = execute(
        &ctx(&t.0),
        &[
            item(SIM_RUN, "sim-100-0000aaaa"),
            item(SIM_RUN, "sim-101-0000bbbb"),
            item(SIM_RUN, "sim-102-0000cccc"),
        ],
        Flags::default(),
    );
    let statuses: Vec<&str> = out.iter().map(|p| p.status).collect();
    assert_eq!(statuses, ["needs_confirmation", "deleted", "not_found"]);
    assert_eq!(out[1].files.len(), 2);
    assert_eq!(out[0].label, "Run sim-100-0000aaaa");
    assert!(dir.join("sim-100-0000aaaa.json").exists());
    assert!(!dir.join("sim-101-0000bbbb.json").exists());
}

#[test]
fn the_audit_keeps_user_device_item_and_size_newest_first() {
    let t = temp("audit");
    let entry = |id: &str, bytes: u64| AuditEntry {
        at_ms: 5,
        user: "administrator".into(),
        device: "Mission iPad".into(),
        kind: RECORDING.into(),
        id: id.into(),
        label: "Fill".into(),
        bytes,
        files: 2,
        result: "deleted".into(),
        protected_confirmed: false,
        accepted_fire_confirmed: false,
        detail: None,
    };
    append_audit(&t.0, &[entry("a", 10)]).unwrap();
    append_audit(&t.0, &[entry("b", 20)]).unwrap();
    let read = read_audit(&t.0, 10);
    assert_eq!(read, vec![entry("b", 20), entry("a", 10)]);
    assert_eq!(read_audit(&t.0, 1).len(), 1);
}

#[tokio::test]
async fn routes_need_the_delete_permission_and_audit_each_delete() {
    use crate::fire_archive::tests::{call, http_state};
    let state = http_state().await;
    let root = crate::recording_export::directory(&state);
    let (manual, manual_dir) = capture(&root, "manual", "2031-03-01_snap", "hardware");
    let (fill, fill_dir) = capture(&root, "fill", "2031-03-01_fill", "hardware");
    let body =
        json!({"items": [{"kind": "recording", "id": manual}, {"kind": "recording", "id": fill}]})
            .to_string();
    for token in [None, Some("viewer-token"), Some("op-token")] {
        for path in [routes::PREVIEW_PATH, routes::DELETE_PATH] {
            let (status, _) = call(&state, "POST", path, token, &body).await;
            assert!(
                matches!(status.as_u16(), 401 | 403),
                "{path} {token:?}: {status}"
            );
        }
    }
    assert!(manual_dir.exists() && fill_dir.exists());
    let (status, preview) = call(
        &state,
        "POST",
        routes::PREVIEW_PATH,
        Some("admin-token"),
        &body,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{preview}");
    assert_eq!(preview["items"][0]["status"], "needs_confirmation");
    assert_eq!(preview["items"][1]["status"], "would_delete");
    assert_eq!(preview["needs"], json!(["protected"]));
    assert_eq!(preview["total_bytes"], preview["items"][1]["bytes"]);
    assert!(
        manual_dir.exists() && fill_dir.exists(),
        "a preview removes nothing"
    );
    let (status, _) = call(
        &state,
        "POST",
        routes::DELETE_PATH,
        Some("admin-token"),
        "{\"items\": []}",
    )
    .await;
    assert_eq!(status.as_u16(), 400);
    let (status, out) = call(
        &state,
        "POST",
        routes::DELETE_PATH,
        Some("admin-token"),
        &body,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{out}");
    assert_eq!(
        (out["deleted"].as_u64(), out["not_deleted"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(out["results"][0]["status"], "needs_confirmation");
    assert_eq!(out["results"][1]["status"], "deleted");
    assert!(manual_dir.exists() && !fill_dir.exists());
    let confirmed = json!({"items": [{"kind": "recording", "id": manual}], "protected": true, "device": "Mission iPad"}).to_string();
    let (_, out) = call(
        &state,
        "POST",
        routes::DELETE_PATH,
        Some("admin-token"),
        &confirmed,
    )
    .await;
    assert_eq!(out["results"][0]["status"], "deleted", "{out}");
    assert!(!manual_dir.exists());
    let (status, audit) = call(&state, "GET", routes::AUDIT_PATH, Some("admin-token"), "").await;
    assert_eq!(status.as_u16(), 200);
    let top = &audit["entries"][0];
    assert_eq!(
        (
            top["user"].as_str(),
            top["device"].as_str(),
            top["id"].as_str(),
            top["result"].as_str()
        ),
        (
            Some("administrator"),
            Some("Mission iPad"),
            Some(manual.as_str()),
            Some("deleted")
        )
    );
    assert!(top["bytes"].as_u64().unwrap() >= 4096);
    let entries = audit["entries"].as_array().unwrap();
    let count = |result: &str| entries.iter().filter(|e| e["result"] == result).count();
    // Refused requests are audited too: 3 tokens x 2 routes x 2 items.
    assert_eq!(
        count("forbidden") + count("unauthorized"),
        12,
        "{entries:?}"
    );
    assert_eq!(
        (
            count("deleting"),
            count("deleted"),
            count("needs_confirmation")
        ),
        (2, 2, 1)
    );
    assert_eq!(count("bad_request"), 1);
    let (status, _) = call(&state, "GET", routes::AUDIT_PATH, Some("op-token"), "").await;
    assert_eq!(status.as_u16(), 403);
    // The settings access list names the permission.
    let (_, access) = call(
        &state,
        "GET",
        crate::settings_access::PATH,
        Some("admin-token"),
        "",
    )
    .await;
    let entry = access["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "delete_saved_data")
        .cloned()
        .unwrap();
    assert_eq!(entry["requires"], json!([["admin"]]));
}

#[test]
fn a_dead_load_cell_fire_with_a_chamber_peak_is_listed_and_protected() {
    let t = temp("deadcell");
    let mut dead = fire("2031-07-01_010101_hitl", 0.0, "pending");
    dead.chamber_valid = true;
    dead.chamber_peak_psi = Some(310.0);
    let mut flow = fire("2031-07-02_010101_hitl", 3.0, "pending");
    flow.fill_after_kg = Some(0.2);
    let none = fire("2031-07-03_010101_hitl", 0.0, "pending");
    for r in [&dead, &flow, &none] {
        fire_record(&t.0, r);
    }
    crate::fire_archive::upgrade::run_with(&t.0, &[], 1).unwrap();
    let listed: Vec<String> = crate::fire_archive::listing::list(&t.0, false)
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert!(
        listed.contains(&dead.id) && listed.contains(&flow.id),
        "{listed:?}"
    );
    assert!(!listed.contains(&none.id));
    let served = crate::fire_archive::get(&t.0, &dead.id).unwrap();
    assert!(
        !served.no_burn() && served.reason.contains("check the load cells"),
        "{}",
        served.reason
    );
    for id in [&dead.id, &flow.id, &none.id] {
        let p = plan_item(&ctx(&t.0), &item(FIRE, id), Flags::default());
        assert_eq!(p.needs, ["protected"], "{id}");
    }
}

#[test]
fn every_item_is_audited_and_the_deleting_line_comes_first() {
    let t = temp("auditorder");
    let (fill, dir) = capture(&t.0, "fill", "2031-08-01_fill", "hardware");
    let (manual, _) = capture(&t.0, "manual", "2031-08-01_snap", "hardware");
    execute(
        &ctx(&t.0),
        &[item(RECORDING, &fill), item(RECORDING, &manual)],
        Flags::default(),
    );
    assert!(!dir.exists());
    let results: Vec<(String, String)> = read_audit(&t.0, 10)
        .into_iter()
        .rev()
        .map(|e| (e.id, e.result))
        .collect();
    assert_eq!(
        results,
        [
            (fill.clone(), "deleting".to_string()),
            (fill, "deleted".to_string()),
            (manual, "needs_confirmation".to_string()),
        ]
    );
    // No audit, no delete: an audit file that cannot be written stops it.
    let t2 = temp("noaudit");
    let (id, dir) = capture(&t2.0, "fill", "2031-08-02_fill", "hardware");
    std::fs::create_dir_all(t2.0.join(AUDIT_FILE)).unwrap();
    let out = execute(&ctx(&t2.0), &[item(RECORDING, &id)], Flags::default());
    assert_eq!(out[0].status, "failed");
    assert!(out[0].refusal.as_deref().unwrap().contains("audit"));
    assert!(dir.exists());
}

#[test]
fn a_capture_held_by_a_recompute_is_refused_and_the_hold_ends() {
    let t = temp("hold");
    let (id, dir) = capture(&t.0, "fill", "2031-09-01_fill", "hardware");
    let held = crate::burn_report::hold_folders(&[dir.clone()]).unwrap();
    let out = execute(&ctx(&t.0), &[item(RECORDING, &id)], ALL);
    assert_eq!(out[0].status, "refused");
    assert!(dir.exists());
    drop(held);
    let out = execute(&ctx(&t.0), &[item(RECORDING, &id)], ALL);
    assert_eq!(out[0].status, "deleted");
    assert!(
        !crate::burn_report::recompute_running(&dir),
        "the delete's own hold ended"
    );
}

#[test]
fn a_fire_record_not_removed_is_not_remembered_as_deleted() {
    let t = temp("rollback");
    let r = fire("2031-10-01_010101_hitl", 3000.0, "pending");
    fire_record(&t.0, &r);
    let plan = crate::fire_archive::delete::plan(&t.0, &r.id).unwrap();
    std::fs::remove_dir_all(&plan.folder).unwrap();
    assert!(crate::fire_archive::delete::delete(&t.0, &plan).is_err());
    assert!(!crate::fire_archive::delete::id_deleted(&t.0, &r.id));
}
