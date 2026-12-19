//! Deleting saved data by hand (docs/backend-contract.md, "Deleting saved data"): event captures
//! and legacy recordings (with everything stored beside them), saved
//! simulator runs and fire archive records. The station stores no FlightForge
//! runs (FlightForge is a separate program that keeps its own files).
//!
//! - **Permission.** An administrator (`delete_saved_data` in
//!   `/api/station/settings/access`). Not the Actions unlock; nothing is sent
//!   to a board.
//! - **Preview.** [`plan_item`] says exactly what would be removed (each file
//!   with its size, relative to the data folder) and what is linked, without
//!   removing anything. A delete plans again and removes only what that plan
//!   names.
//! - **Confirmations.** A protected item (a fire capture, a launch capture, an
//!   operator's saved capture such as "Save last 5 minutes", a pinned run, a
//!   fire archive record that is not simulated) needs `protected: true`; one the motor fit uses needs
//!   `accepted_fire: true`, and the plan names the consequence.
//! - **Never.** Anything outside the data folders (ids are parsed, never
//!   joined as paths; every folder must be the real one under the data
//!   folder, no links), a rolling segment, the recording being written, a
//!   capture still being saved or written (partial or journal files, a burn
//!   report recompute, a board SD lead-up download), a running simulator run.
//! - **Audit.** Every delete request is appended to
//!   `<data>/data_delete_audit.jsonl` (user, device, item, size, result),
//!   refused ones (401/403/400) too. A removal is preceded by its `deleting`
//!   line: if that cannot be written, nothing is removed. Each removal is
//!   logged and written to the station messages.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

mod recordings;
pub(crate) mod routes;
#[cfg(test)]
mod tests;

pub(crate) use routes::routes;

/// The audit file under the data folder (one JSON object per line).
pub(crate) const AUDIT_FILE: &str = "data_delete_audit.jsonl";
/// The most items one call may name.
pub(crate) const MAX_ITEMS: usize = 200;

/// The item kinds.
pub(crate) const RECORDING: &str = "recording";
pub(crate) const SIM_RUN: &str = "sim_run";
pub(crate) const FIRE: &str = "fire_archive";
pub(crate) const FLIGHTFORGE_RUN: &str = "flightforge_run";

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItemRef {
    pub kind: String,
    pub id: String,
}

/// The confirmations a caller gives.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Flags {
    /// The caller was told the item is protected.
    pub protected: bool,
    /// The caller was told the motor fit uses the item, and the consequence.
    pub accepted_fire: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct FileEntry {
    /// Relative to the data folder.
    pub path: String,
    pub bytes: u64,
    /// What it is: `recording`, `manifest`, `burn_report`, `csv`,
    /// `board_sd`, `attachment`, `fire_record`, `trace`, `sim_run`, `file`.
    pub what: &'static str,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct Linked {
    pub kind: &'static str,
    pub id: String,
    pub label: String,
    /// `deleted` (goes with the item) or `kept`.
    pub action: &'static str,
    pub note: String,
}

/// What removing the item does, found from the files on disk now.
#[derive(Clone, Debug)]
pub(crate) enum Target {
    /// A whole folder (a capture, a fire record).
    Folder(PathBuf),
    /// Single files and their SQLite journals.
    Files(Vec<PathBuf>),
    SimRun {
        dir: PathBuf,
        id: String,
    },
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Plan {
    pub kind: String,
    pub id: String,
    pub label: String,
    /// Preview: `would_delete`, `needs_confirmation`, `refused`, `not_found`.
    /// Delete: `deleted`, `needs_confirmation`, `refused`, `not_found`, `failed`.
    pub status: &'static str,
    pub found: bool,
    pub protected: bool,
    pub protected_reason: Option<String>,
    /// The motor fit uses this item (or the fire record made from it).
    pub accepted_fire: bool,
    /// What deleting it does to the planner's motor model.
    pub consequence: Option<String>,
    /// Confirmations still missing: `protected`, `accepted_fire`.
    pub needs: Vec<&'static str>,
    /// Why it is refused (or why it failed).
    pub refusal: Option<String>,
    pub bytes: u64,
    pub files: Vec<FileEntry>,
    pub linked: Vec<Linked>,
    #[serde(skip)]
    pub target: Option<Target>,
    /// A capture made into fire records: (recording id, burn report id).
    #[serde(skip)]
    pub capture_link: Option<(String, String)>,
    /// A capture folder as the burn report queue names it.
    #[serde(skip)]
    pub report_folders: Vec<PathBuf>,
}

impl Plan {
    fn new(item: &ItemRef) -> Self {
        Self {
            kind: item.kind.clone(),
            id: item.id.clone(),
            label: String::new(),
            status: "not_found",
            found: false,
            protected: false,
            protected_reason: None,
            accepted_fire: false,
            consequence: None,
            needs: Vec::new(),
            refusal: None,
            bytes: 0,
            files: Vec::new(),
            linked: Vec::new(),
            target: None,
            capture_link: None,
            report_folders: Vec::new(),
        }
    }
    pub(crate) fn refuse(&mut self, why: impl Into<String>) {
        if self.refusal.is_none() {
            self.refusal = Some(why.into());
        }
    }
    pub(crate) fn protect(&mut self, why: impl Into<String>) {
        if !self.protected {
            self.protected = true;
            self.protected_reason = Some(why.into());
        }
    }
    /// Sets `status` and `needs` for the confirmations given.
    fn decide(&mut self, flags: Flags) {
        self.needs.clear();
        if self.protected && !flags.protected {
            self.needs.push("protected");
        }
        if self.accepted_fire && !flags.accepted_fire {
            self.needs.push("accepted_fire");
        }
        self.status = if self.refusal.is_some() {
            "refused"
        } else if !self.found {
            "not_found"
        } else if !self.needs.is_empty() {
            "needs_confirmation"
        } else {
            "would_delete"
        };
    }
}

/// Where the station keeps its data, and what is being written now.
#[derive(Clone, Debug)]
pub(crate) struct Ctx {
    /// The data folder (`recording_export::directory`).
    pub root: PathBuf,
    /// The recording the DB actor writes now (a rolling segment or a legacy file).
    pub active_db: Option<PathBuf>,
}

/// The data folder, resolved (None: it does not exist).
pub(crate) fn real_root(root: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(root).ok()
}

/// Whether `path` is a real folder at exactly that place (no link on the way).
pub(crate) fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && std::fs::canonicalize(path).is_ok_and(|c| c == path)
}

/// Whether `path` is a plain file (not a link) whose folder is the real one.
pub(crate) fn real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        && path.parent().is_some_and(real_dir)
}

pub(crate) fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Every file under `dir`, links not followed (a link is listed, not its target).
pub(crate) fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            walk(&path, out);
        } else {
            out.push((path, if meta.is_file() { meta.len() } else { 0 }));
        }
    }
}

/// Plans one item (removes nothing).
pub(crate) fn plan_item(ctx: &Ctx, item: &ItemRef, flags: Flags) -> Plan {
    let mut plan = Plan::new(item);
    match item.kind.as_str() {
        RECORDING => recordings::plan(ctx, &mut plan),
        SIM_RUN => plan_sim(ctx, &mut plan),
        FIRE => plan_fire(ctx, &mut plan),
        FLIGHTFORGE_RUN => plan.refuse(
            "The station stores no FlightForge runs: FlightForge runs as a separate program and keeps its own files.",
        ),
        _ => plan.refuse(format!(
            "Unknown kind {:?}: recording, sim_run or fire_archive.",
            item.kind
        )),
    }
    plan.bytes = plan.files.iter().map(|f| f.bytes).sum();
    plan.decide(flags);
    plan
}

fn plan_sim(ctx: &Ctx, plan: &mut Plan) {
    use crate::sim_runs::store;
    if !store::valid_id(&plan.id) {
        plan.refuse("Not a simulator run id.");
        return;
    }
    let Some(root) = real_root(&ctx.root) else {
        return;
    };
    let dir = root.join(store::DIR);
    if !real_dir(&dir) {
        return;
    }
    for (path, what) in [
        (store::doc_path(&dir, &plan.id), "sim_run"),
        (store::meta_path(&dir, &plan.id), "sim_run"),
    ] {
        if real_file(&path) {
            plan.files.push(FileEntry {
                path: rel(&root, &path),
                bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                what,
            });
        }
    }
    plan.found = !plan.files.is_empty();
    if !plan.found {
        return;
    }
    let meta: serde_json::Value = std::fs::read(store::meta_path(&dir, &plan.id))
        .ok()
        .or_else(|| std::fs::read(store::doc_path(&dir, &plan.id)).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    plan.label = meta["name"]
        .as_str()
        .filter(|n| !n.is_empty())
        .or(meta["label"].as_str())
        .unwrap_or("Simulator run")
        .to_string();
    if store::running_id().as_deref() == Some(plan.id.as_str()) {
        plan.refuse("This run is still running: stop it first.");
    }
    if meta["pinned"] == true {
        plan.protect("A pinned run (the retention keeps pinned runs).");
    }
    plan.target = Some(Target::SimRun {
        dir,
        id: plan.id.clone(),
    });
}

fn plan_fire(ctx: &Ctx, plan: &mut Plan) {
    use crate::fire_archive::delete as fire;
    if !fire::valid_id(&plan.id) {
        plan.refuse("Not a fire archive id.");
        return;
    }
    let Some(root) = real_root(&ctx.root) else {
        return;
    };
    let Some(record) = fire::plan(&root, &plan.id) else {
        return;
    };
    plan.found = true;
    let r = &record.record;
    plan.label = if r.date.is_empty() {
        r.label.clone()
    } else {
        format!("{} ({})", r.label, r.date)
    };
    let mut files = Vec::new();
    walk(&record.folder, &mut files);
    for (path, bytes) in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        plan.files.push(FileEntry {
            path: rel(&root, &path),
            bytes,
            what: match name {
                "fire.json" => "fire_record",
                _ if name.ends_with(".csv") => "trace",
                _ => "file",
            },
        });
    }
    // Every real record is protected, a no-burn record too: a dead load cell
    // can make a real fire read 0 N·s.
    if !r.simulated {
        plan.protect("A test fire record (the fire archive keeps one record per motor burn).");
    }
    plan.accepted_fire = record.in_fit;
    plan.consequence = record.consequence.clone();
    if let Some(capture) = r.capture_id.clone().or(r.burn_report_id.clone()) {
        plan.linked.push(Linked {
            kind: "capture",
            id: capture,
            label: "The capture and its burn report".into(),
            action: "kept",
            note: "The capture and its burn report stay. A later recompute of the burn report does not add this record back.".into(),
        });
    }
    if r.source == "seed" {
        plan.linked.push(Linked {
            kind: "seed",
            id: r.id.clone(),
            label: "Shipped with the station".into(),
            action: "kept",
            note: "A record shipped with the station: it is not written back at the next start."
                .into(),
        });
    }
    plan.target = Some(Target::Folder(record.folder));
}

/// Who deletes, for the audit.
#[derive(Clone, Debug)]
pub(crate) struct Who {
    pub user: String,
    pub device: String,
    pub at_ms: i64,
}

impl Who {
    pub(crate) fn entry(&self, p: &Plan, result: &str, flags: Flags) -> AuditEntry {
        AuditEntry {
            at_ms: self.at_ms,
            user: self.user.clone(),
            device: self.device.clone(),
            kind: p.kind.clone(),
            id: p.id.clone(),
            label: p.label.clone(),
            bytes: p.bytes,
            files: p.files.len(),
            result: result.into(),
            protected_confirmed: flags.protected,
            accepted_fire_confirmed: flags.accepted_fire,
            detail: p.refusal.clone(),
        }
    }
}

/// Plans each item again and removes the ones whose confirmations were
/// given. Items repeated in `items` are handled once. Every item is audited;
/// an item is removed only after its `deleting` line is written (no audit,
/// no delete). A capture folder is held against a burn report recompute
/// from the check to the removal.
pub(crate) fn execute(ctx: &Ctx, items: &[ItemRef], flags: Flags, who: &Who) -> Vec<Plan> {
    let mut seen: Vec<&ItemRef> = Vec::new();
    let mut out = Vec::new();
    for item in items {
        if seen.contains(&item) {
            continue;
        }
        seen.push(item);
        let mut plan = plan_item(ctx, item, flags);
        let hold = if plan.status == "would_delete" && !plan.report_folders.is_empty() {
            let hold = crate::burn_report::hold_folders(&plan.report_folders);
            if hold.is_none() {
                plan.status = "refused";
                plan.refusal =
                    Some("Its burn report is being computed now. Try again in a minute.".into());
            }
            hold
        } else {
            None
        };
        if plan.status == "would_delete" {
            if let Err(error) = append_audit(&ctx.root, &[who.entry(&plan, "deleting", flags)]) {
                plan.status = "failed";
                plan.refusal = Some(format!(
                    "Not deleted: the audit could not be written ({error})."
                ));
            } else {
                match remove(ctx, &plan) {
                    Ok(()) => {
                        plan.status = "deleted";
                        // The Simulator pages re-read the list that changed.
                        crate::sim_progress::bump(if plan.kind == SIM_RUN {
                            crate::sim_progress::List::Runs
                        } else {
                            crate::sim_progress::List::Recordings
                        });
                    }
                    Err(error) => {
                        plan.status = "failed";
                        plan.refusal = Some(format!("Not deleted: {error}"));
                    }
                }
            }
        }
        drop(hold);
        if let Err(error) = append_audit(&ctx.root, &[who.entry(&plan, plan.status, flags)]) {
            log::warn!("data delete: audit not written for {}: {error}", plan.id);
        }
        out.push(plan);
    }
    out
}

fn remove(ctx: &Ctx, plan: &Plan) -> std::io::Result<()> {
    let target = plan
        .target
        .as_ref()
        .ok_or_else(|| std::io::Error::other("nothing to remove"))?;
    match (plan.kind.as_str(), target) {
        (FIRE, Target::Folder(_)) => {
            let root = real_root(&ctx.root).ok_or_else(|| std::io::Error::other("no data"))?;
            let record = crate::fire_archive::delete::plan(&root, &plan.id)
                .ok_or_else(|| std::io::Error::other("the record is gone"))?;
            crate::fire_archive::delete::delete(&root, &record)
        }
        (_, Target::Folder(folder)) => {
            if let Some((capture, report)) = &plan.capture_link {
                crate::fire_archive::delete::detach_capture(&ctx.root, capture, report);
            }
            std::fs::remove_dir_all(folder)?;
            for f in &plan.report_folders {
                crate::burn_report::forget_folder(f);
            }
            Ok(())
        }
        (_, Target::Files(files)) => {
            for file in files {
                crate::recording_store::remove_sqlite_files(file);
                if file.exists() {
                    std::fs::remove_file(file)?;
                }
            }
            Ok(())
        }
        (_, Target::SimRun { dir, id }) => {
            if crate::sim_runs::store::delete(dir, id) {
                Ok(())
            } else {
                Err(std::io::Error::other("the run's files were not removed"))
            }
        }
    }
}

// ------------------------------------------------------------------ audit

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct AuditEntry {
    pub at_ms: i64,
    pub user: String,
    pub device: String,
    pub kind: String,
    pub id: String,
    pub label: String,
    pub bytes: u64,
    pub files: usize,
    /// `deleting` (written before the removal), then `deleted` or `failed`;
    /// `refused`, `needs_confirmation`, `not_found`; for a refused request
    /// `unauthorized`, `forbidden` or `bad_request`.
    pub result: String,
    pub protected_confirmed: bool,
    pub accepted_fire_confirmed: bool,
    pub detail: Option<String>,
}

pub(crate) fn append_audit(root: &Path, entries: &[AuditEntry]) -> std::io::Result<()> {
    use std::io::Write;
    if entries.is_empty() {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(AUDIT_FILE))?;
    let mut text = String::new();
    for e in entries {
        text.push_str(&serde_json::to_string(e).unwrap_or_default());
        text.push('\n');
    }
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// The newest `limit` audit entries, newest first.
pub(crate) fn read_audit(root: &Path, limit: usize) -> Vec<AuditEntry> {
    let text = std::fs::read_to_string(root.join(AUDIT_FILE)).unwrap_or_default();
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str(l).ok())
        .take(limit)
        .collect()
}
