//! Planning the delete of a recording: an event capture with everything in
//! its folder (burn report, CSV exports, board SD launch files, imported
//! replay data, attachments), one attachment, or a legacy session file with
//! its CSV. Rolling segments belong to the ring budget and are refused.
use super::{Ctx, FileEntry, Linked, Plan, Target, real_dir, real_file, real_root, rel, walk};
use crate::recording_store::{
    CAPTURE_FILE, EventKind, MANIFEST_FILE, PARTIAL_FILE, RecordingId, events_dir, read_manifest,
};
use std::path::{Path, PathBuf};

/// File names a writer leaves while it writes.
fn being_written(name: &str) -> bool {
    name == PARTIAL_FILE
        || [
            ".partial", ".tmp", ".part", "-journal", "-wal", ".journal", ".wal",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}

pub(super) fn plan(ctx: &Ctx, plan: &mut Plan) {
    let Some(parsed) = RecordingId::parse(&plan.id) else {
        plan.refuse("Not a recording id.");
        return;
    };
    let Some(root) = real_root(&ctx.root) else {
        return;
    };
    match parsed {
        RecordingId::Segment(_) => {
            plan.found = real_file(&root.join(parsed.relative_path()));
            plan.label = "Rolling segment".into();
            plan.refuse(
                "Rolling segments are managed by the ring budget. Save a manual capture to keep this data.",
            );
        }
        RecordingId::Legacy(name) => legacy(ctx, &root, &name, plan),
        RecordingId::Event { kind, folder, file } => {
            event(&root, &ctx.root, kind, &folder, file.as_deref(), plan)
        }
    }
}

fn legacy(ctx: &Ctx, root: &Path, name: &str, plan: &mut Plan) {
    let path = root.join(name);
    if !real_file(&path) {
        return;
    }
    plan.found = true;
    plan.label = format!("Recording {name}");
    let active = ctx.active_db.as_ref().is_some_and(|a| {
        a.file_name() == path.file_name()
            && std::fs::canonicalize(a)
                .ok()
                .and_then(|c| c.parent().map(Path::to_path_buf))
                .is_none_or(|p| p == root)
    });
    if active {
        plan.refuse("This is the recording being written now.");
    }
    if !crate::telemetry_db::sqlite_sidecars_present(&path.to_string_lossy()).is_empty() {
        plan.refuse("This recording is still being written (its journal is open).");
    }
    let mut targets = vec![path.clone()];
    plan.files.push(FileEntry {
        path: rel(root, &path),
        bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        what: "recording",
    });
    let csv = path.with_extension("csv");
    if real_file(&csv) {
        plan.files.push(FileEntry {
            path: rel(root, &csv),
            bytes: std::fs::metadata(&csv).map(|m| m.len()).unwrap_or(0),
            what: "csv",
        });
        plan.linked.push(Linked {
            kind: "csv",
            id: rel(root, &csv),
            label: "CSV export".into(),
            action: "deleted",
            note: "The CSV written beside the recording.".into(),
        });
        targets.push(csv);
    }
    plan.target = Some(Target::Files(targets));
}

fn what_of(folder: &Path, path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let top = path.parent() == Some(folder);
    if path
        .strip_prefix(folder)
        .is_ok_and(|r| r.starts_with(crate::recording_store::board_sd::BOARD_SD_DIR))
    {
        return "board_sd";
    }
    match name {
        CAPTURE_FILE if top => "recording",
        MANIFEST_FILE if top => "manifest",
        crate::burn_report::REPORT_FILE | crate::burn_report::CURVE_FILE => "burn_report",
        _ if name.ends_with(".csv") => "csv",
        _ if name.ends_with(".db") => "attachment",
        _ => "file",
    }
}

fn event(
    root: &Path,
    raw_root: &Path,
    kind: EventKind,
    folder_name: &str,
    file: Option<&str>,
    plan: &mut Plan,
) {
    let folder = events_dir(root).join(kind.id()).join(folder_name);
    if !real_dir(&folder) || !folder.starts_with(root) {
        return;
    }
    let Some(manifest) = read_manifest(&folder) else {
        if folder.join(PARTIAL_FILE).exists() || folder.join(CAPTURE_FILE).exists() {
            plan.found = true;
            plan.refuse("This capture is still being saved.");
        }
        return;
    };
    plan.found = true;
    let label = if manifest.label.is_empty() {
        kind.title().to_string()
    } else {
        format!("{}: {}", kind.title(), manifest.label)
    };
    // What is written into the folder now.
    let mut all = Vec::new();
    walk(&folder, &mut all);
    if let Some((busy, _)) = all.iter().find(|(p, _)| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(being_written)
    }) {
        plan.refuse(format!(
            "This capture is still being written ({}).",
            rel(root, busy)
        ));
    }
    let raw_folder = events_dir(raw_root).join(kind.id()).join(folder_name);
    plan.report_folders = vec![folder.clone(), raw_folder];
    if plan
        .report_folders
        .iter()
        .any(|f| crate::burn_report::recompute_running(f))
    {
        plan.refuse("Its burn report is being computed now. Try again in a minute.");
    }
    let capture_rel = rel(root, &folder);
    if ["DAQ", "FC"].into_iter().any(|board| {
        crate::sd_download::leadup::load_board(root, board)
            .iter()
            .any(|j| {
                !j.done
                    && j.capture == capture_rel
                    && matches!(j.phase.as_str(), "searching" | "fetching" | "downloading")
            })
    }) {
        plan.refuse("A board SD lead-up file is being downloaded into this capture now.");
    }
    // Protection and the fire records made from it.
    let report_id = format!("{}.{folder_name}", kind.id());
    let capture_id = RecordingId::event_id(kind, folder_name);
    let fires = crate::fire_archive::delete::records_of_capture(raw_root, &capture_id, &report_id);
    let has_report = folder.join(crate::burn_report::REPORT_FILE).exists();
    if kind == EventKind::Manual {
        plan.protect(
            "Saved by an operator (\"Save last 5 minutes\" or a snapshot), so it is kept until deleted on purpose.",
        );
    } else if has_report || !fires.is_empty() {
        plan.protect("A fire capture: it holds the burn report of a motor burn.");
    } else if kind == EventKind::Launch {
        plan.protect("A launch capture.");
    }
    if let Some(fire) = fires.iter().find(|f| f.in_fit) {
        plan.accepted_fire = true;
        plan.consequence = Some(format!(
            "The motor model is fitted from this capture's fire ({}). Its fire archive record stays and the fit keeps using it, but the capture's data and burn report are gone: the report can no longer be recomputed (for example with a later DAQ SD file).",
            fire.label
        ));
    }
    match file {
        None => {
            plan.label = label;
            for (path, bytes) in &all {
                plan.files.push(FileEntry {
                    path: rel(root, path),
                    bytes: *bytes,
                    what: what_of(&folder, path),
                });
            }
            if has_report {
                plan.linked.push(Linked {
                    kind: "burn_report",
                    id: report_id.clone(),
                    label: "Burn report".into(),
                    action: "deleted",
                    note: "The burn report and its thrust curve are stored in the capture.".into(),
                });
            }
            let mut boards: Vec<String> = plan
                .files
                .iter()
                .filter(|f| f.what == "board_sd")
                .filter_map(|f| {
                    Path::new(&f.path)
                        .strip_prefix(&capture_rel)
                        .ok()?
                        .components()
                        .nth(1)
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                })
                .collect();
            boards.dedup();
            for board in boards {
                plan.linked.push(Linked {
                    kind: "board_sd",
                    id: format!("{capture_id}/{board}"),
                    label: format!("{board} SD launch files"),
                    action: "deleted",
                    note: "Board SD files attached to the capture.".into(),
                });
            }
            for f in plan.files.clone() {
                if matches!(f.what, "attachment" | "csv") {
                    plan.linked.push(Linked {
                        kind: f.what,
                        id: f.path.clone(),
                        label: if f.what == "csv" {
                            "CSV export".into()
                        } else {
                            "Attached recording".into()
                        },
                        action: "deleted",
                        note: "Stored in the capture folder.".into(),
                    });
                }
            }
            for fire in &fires {
                plan.linked.push(Linked {
                    kind: "fire_archive",
                    id: fire.id.clone(),
                    label: fire.label.clone(),
                    action: "kept",
                    note: "The fire archive record stays with its own copy of the thrust curve and traces; delete it separately.".into(),
                });
            }
            if !fires.is_empty() {
                plan.capture_link = Some((capture_id, report_id));
            }
            plan.target = Some(Target::Folder(folder));
        }
        Some(file) => {
            let path = folder.join(format!("{file}.db"));
            if !real_file(&path) {
                plan.found = false;
                return;
            }
            plan.label = format!("{label} (attachment {file})");
            if !crate::telemetry_db::sqlite_sidecars_present(&path.to_string_lossy()).is_empty() {
                plan.refuse("This attachment is still being written (its journal is open).");
            }
            let mut targets: Vec<PathBuf> = vec![path.clone()];
            plan.files.push(FileEntry {
                path: rel(root, &path),
                bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                what: "attachment",
            });
            let csv = path.with_extension("csv");
            if real_file(&csv) {
                plan.files.push(FileEntry {
                    path: rel(root, &csv),
                    bytes: std::fs::metadata(&csv).map(|m| m.len()).unwrap_or(0),
                    what: "csv",
                });
                targets.push(csv);
            }
            plan.linked.push(Linked {
                kind: "capture",
                id: capture_id,
                label: plan.label.clone(),
                action: "kept",
                note: "Only the attachment is removed; the capture stays.".into(),
            });
            // Removing an attachment changes no fire record.
            plan.accepted_fire = false;
            plan.consequence = None;
            plan.target = Some(Target::Files(targets));
        }
    }
}
