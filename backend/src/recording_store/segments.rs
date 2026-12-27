//! Ring segments, disk state and the capture `Store`.

use super::*;

pub(crate) fn segment_stamp_ms(file_name: &str) -> Option<i64> {
    let stamp = file_name
        .strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(".db")?;
    parse_stamp_ms(stamp)
}
pub(super) fn parse_stamp_ms(stamp: &str) -> Option<i64> {
    static FORMAT: &[time::format_description::FormatItem<'static>] = time::macros::format_description!(
        "[year]-[month]-[day]_[hour]-[minute]-[second]_[subsecond digits:3]"
    );
    let dt = time::PrimitiveDateTime::parse(stamp, FORMAT).ok()?;
    Some((dt.assume_utc().unix_timestamp_nanos() / 1_000_000) as i64)
}
pub(crate) fn stamp(ms: i64) -> String {
    crate::telemetry_db::human_readable_session_stamp(ms)
}
pub(crate) fn slug(label: &str) -> String {
    let mut out = String::new();
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        "capture".into()
    } else {
        out
    }
}
// ---------------------------------------------------------------------------
// Ring segments
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegmentFile {
    pub name: String,
    pub path: PathBuf,
    pub start_ms: i64,
    /// Database plus any WAL/SHM sidecar.
    pub bytes: u64,
}
pub(super) fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}
pub(crate) fn sqlite_bytes(path: &Path) -> u64 {
    let base = path.display().to_string();
    file_len(path)
        + file_len(Path::new(&format!("{base}-wal")))
        + file_len(Path::new(&format!("{base}-shm")))
}
/// Segments sorted oldest first. Unparseable names are ignored (never deleted).
pub(crate) fn scan_segments(dir: &Path) -> Vec<SegmentFile> {
    let mut segments: Vec<SegmentFile> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let start_ms = segment_stamp_ms(&name)?;
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            if !meta.is_file() {
                return None;
            }
            Some(SegmentFile {
                bytes: sqlite_bytes(&entry.path()),
                path: entry.path(),
                name,
                start_ms,
            })
        })
        .collect();
    segments.sort_by(|a, b| (a.start_ms, &a.name).cmp(&(b.start_ms, &b.name)));
    segments
}
pub(crate) fn remove_sqlite_files(path: &Path) {
    let base = path.display().to_string();
    for p in [
        base.clone(),
        format!("{base}-wal"),
        format!("{base}-shm"),
        format!("{base}-journal"),
    ] {
        let _ = std::fs::remove_file(p);
    }
}
pub(crate) fn new_segment_path(dir: &Path, now_ms: i64) -> PathBuf {
    let mut ms = now_ms;
    loop {
        let path = dir.join(format!("{SEGMENT_PREFIX}{}.db", stamp(ms)));
        if !path.exists() {
            return path;
        }
        ms += 1;
    }
}
/// The ring's pointer to the segment being written (`note_current_segment`):
/// which segment was written last, whatever the wall clock or the file times
/// say (a Pi without a real-time clock may start behind yesterday).
pub(crate) const CURRENT_SEGMENT_FILE: &str = "current-segment";
/// Points the ring at `segment` (just opened): written to a temporary file,
/// flushed, renamed over the pointer, and the folder flushed. If the pointer
/// cannot be replaced, the old one is removed, so it never names an older
/// segment than the one being written (the seed then scans the ring).
pub(crate) fn note_current_segment(dir: &Path, segment: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let pointer = dir.join(CURRENT_SEGMENT_FILE);
    let temporary = dir.join(format!("{CURRENT_SEGMENT_FILE}.tmp"));
    let replaced = segment
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| segment_stamp_ms(name).is_some())
        .ok_or_else(|| std::io::Error::other("not a ring segment"))
        .and_then(|name| {
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(format!("{name}\n").as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temporary, &pointer)
        });
    if let Err(error) = replaced {
        let _ = std::fs::remove_file(&temporary);
        forget_current_segment(dir);
        return Err(error);
    }
    std::fs::File::open(dir)?.sync_all()
}
/// Removes the ring pointer (and flushes the folder): the segment written
/// last is then unknown, and the seed scans the ring, held fail-closed if
/// any segment holds FC rows. For a pointer that cannot be replaced, and for
/// a segment whose start rows could not be written.
pub(crate) fn forget_current_segment(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(CURRENT_SEGMENT_FILE));
    let _ = std::fs::File::open(dir).and_then(|folder| folder.sync_all());
}
/// The segment the ring pointer names, if it names one that exists.
pub(crate) fn current_segment(dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dir.join(CURRENT_SEGMENT_FILE)).ok()?;
    let name = text.trim();
    if segment_stamp_ms(name).is_none() || name.contains(['/', '\\']) {
        return None;
    }
    let path = dir.join(name);
    std::fs::symlink_metadata(&path)
        .is_ok_and(|meta| meta.is_file())
        .then_some(path)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskState {
    #[default]
    Unknown,
    Ok,
    Low,
    Critical,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct RingStatus {
    pub enabled: bool,
    pub segments: usize,
    pub bytes: u64,
    /// The configured ceiling.
    pub budget_bytes: u64,
    /// The budget applied now (ceiling, limited by free disk above the reserve).
    pub effective_budget_bytes: u64,
    pub segment_bytes: u64,
    pub oldest_ms: Option<i64>,
    pub newest_ms: Option<i64>,
    pub active_segment: Option<String>,
    pub free_bytes: Option<u64>,
    pub disk: DiskState,
    pub deleted_segments: u64,
    pub pinned_from_ms: Option<i64>,
    pub warning: Option<String>,
}
// ---------------------------------------------------------------------------
// Capture manager
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub serial: u64,
    pub kind: EventKind,
    /// Deduplicates triggers (a sequence run id, "flight", "igt", ...).
    pub key: String,
    pub label: String,
    pub event_start_ms: i64,
    pub window_start_ms: i64,
    pub event_end_ms: Option<i64>,
    pub post_roll_ms: i64,
    pub max_end_ms: i64,
    pub result: Option<String>,
    pub operator: Option<String>,
    pub station_mode: String,
    /// "hardware", "firmware_sim" or "internal_flight_sim" (None: recorded before provenance was kept).
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub details: serde_json::Value,
    #[serde(default, skip)]
    pub materializing: bool,
}
impl Capture {
    pub(super) fn ready_at(&self) -> Option<i64> {
        self.event_end_ms
            .map(|end| end.saturating_add(self.post_roll_ms))
    }
    /// Run-keyed captures cannot continue across a restart; state-keyed ones
    /// (launch, abort, ground test) continue until their state ends.
    pub(super) fn survives_restart(&self) -> bool {
        matches!(
            self.kind,
            EventKind::Launch | EventKind::Hitl | EventKind::Abort | EventKind::GroundTest
        )
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureBrief {
    pub kind: EventKind,
    pub title: String,
    pub label: String,
    pub event_start_ms: i64,
    /// Set once the event ended and only the post-roll remains.
    pub event_end_ms: Option<i64>,
}
#[derive(Default)]
pub(super) struct Inner {
    pub(super) settings: Settings,
    pub(super) captures: Vec<Capture>,
    pub(super) next_serial: u64,
    pub(super) dirty: bool,
    pub(super) ring: RingStatus,
    pub(super) saved: u64,
}
/// Shared capture/ring state. Hooks only touch RAM; the DB actor and the
/// capture task own all file work.
#[derive(Default)]
pub struct Store {
    pub(super) inner: Mutex<Inner>,
    pub(super) rolling: std::sync::atomic::AtomicBool,
}
pub(crate) struct BeginRequest<'a> {
    pub kind: EventKind,
    pub key: &'a str,
    pub label: &'a str,
    pub operator: Option<&'a str>,
    pub details: serde_json::Value,
}
impl Store {
    /// Production enables the ring before the DB actor starts. Fixtures that
    /// never enable it keep every capture hook inert.
    pub fn enable_rolling(&self) {
        self.rolling
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn rolling_enabled(&self) -> bool {
        self.rolling.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub fn settings(&self) -> Settings {
        self.inner.lock().unwrap().settings.clone()
    }
    pub(crate) fn set_settings(&self, settings: Settings) {
        self.inner.lock().unwrap().settings = settings;
    }
    pub fn ring_status(&self) -> RingStatus {
        self.inner.lock().unwrap().ring.clone()
    }
    pub(crate) fn set_ring_status(&self, status: RingStatus) {
        self.inner.lock().unwrap().ring = status;
    }
    pub fn captures(&self) -> Vec<Capture> {
        self.inner.lock().unwrap().captures.clone()
    }
    pub fn briefs(&self) -> Vec<CaptureBrief> {
        self.inner
            .lock()
            .unwrap()
            .captures
            .iter()
            .map(|c| CaptureBrief {
                kind: c.kind,
                title: c.kind.title().into(),
                label: c.label.clone(),
                event_start_ms: c.event_start_ms,
                event_end_ms: c.event_end_ms,
            })
            .collect()
    }
    /// Earliest data any pending capture still needs.
    pub fn pin_ms(&self) -> Option<i64> {
        self.inner
            .lock()
            .unwrap()
            .captures
            .iter()
            .map(|c| c.window_start_ms)
            .min()
    }

    /// Starts (or re-opens, while only its post-roll remains) a capture.
    /// Returns true when the set of captures changed.
    pub(crate) fn begin(&self, request: BeginRequest<'_>, now_ms: i64, station_mode: &str) -> bool {
        if !self.rolling_enabled() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        let policy = inner.settings.policy(request.kind);
        if !policy.auto && request.kind != EventKind::Manual {
            return false;
        }
        if let Some(existing) = inner
            .captures
            .iter_mut()
            .find(|c| c.kind == request.kind && c.key == request.key && !c.materializing)
        {
            if existing.event_end_ms.is_none() {
                return false;
            }
            existing.event_end_ms = None;
            existing.result = None;
            existing.max_end_ms = now_ms.saturating_add(i64::from(policy.max_duration_s) * 1000);
            inner.dirty = true;
            return true;
        }
        let serial = inner.next_serial;
        inner.next_serial += 1;
        inner.captures.push(Capture {
            serial,
            kind: request.kind,
            key: request.key.to_owned(),
            label: request.label.to_owned(),
            event_start_ms: now_ms,
            window_start_ms: now_ms.saturating_sub(i64::from(policy.pre_roll_s) * 1000),
            event_end_ms: None,
            post_roll_ms: i64::from(policy.post_roll_s) * 1000,
            max_end_ms: now_ms.saturating_add(i64::from(policy.max_duration_s) * 1000),
            result: None,
            operator: request.operator.map(str::to_owned),
            station_mode: station_mode.to_owned(),
            provenance: Some(crate::firmware_sim_mode::provenance().to_owned()),
            details: request.details,
            materializing: false,
        });
        inner.dirty = true;
        true
    }

    pub(crate) fn end(&self, kind: EventKind, key: &str, now_ms: i64, result: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(capture) = inner
            .captures
            .iter_mut()
            .find(|c| c.kind == kind && c.key == key && c.event_end_ms.is_none())
        else {
            return false;
        };
        capture.event_end_ms = Some(now_ms);
        capture.result = Some(result.to_owned());
        inner.dirty = true;
        true
    }

    pub(crate) fn is_open(&self, kind: EventKind, key: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .captures
            .iter()
            .any(|c| c.kind == kind && c.key == key && c.event_end_ms.is_none())
    }

    /// Adds each field of `fields` the open capture `(kind, key)` does not
    /// have yet to its `details` (kept fields are never replaced). Returns
    /// true when one was added.
    pub(crate) fn add_open_details(
        &self,
        kind: EventKind,
        key: &str,
        fields: serde_json::Value,
    ) -> bool {
        let serde_json::Value::Object(fields) = fields else {
            return false;
        };
        let mut inner = self.inner.lock().unwrap();
        let Some(details) = inner
            .captures
            .iter_mut()
            .find(|c| c.kind == kind && c.key == key && c.event_end_ms.is_none())
            .and_then(|c| c.details.as_object_mut())
        else {
            return false;
        };
        let mut added = false;
        for (name, value) in fields {
            if !details.contains_key(&name) {
                details.insert(name, value);
                added = true;
            }
        }
        if added {
            inner.dirty = true;
        }
        added
    }

    /// `details.trigger` of the open capture `(kind, key)`.
    pub(crate) fn open_trigger(&self, kind: EventKind, key: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .captures
            .iter()
            .find(|c| c.kind == kind && c.key == key && c.event_end_ms.is_none())
            .and_then(|c| c.details.get("trigger")?.as_str().map(str::to_owned))
    }

    /// An operator snapshot of the last `before_s` (and optionally the next
    /// `after_s`) seconds. Returns its serial.
    pub(crate) fn manual(
        &self,
        label: &str,
        before_s: u32,
        after_s: u32,
        operator: Option<&str>,
        now_ms: i64,
        station_mode: &str,
    ) -> Option<u64> {
        if !self.rolling_enabled() {
            return None;
        }
        let mut inner = self.inner.lock().unwrap();
        let serial = inner.next_serial;
        inner.next_serial += 1;
        let end = now_ms.saturating_add(i64::from(after_s) * 1000);
        inner.captures.push(Capture {
            serial,
            kind: EventKind::Manual,
            key: format!("manual-{serial}"),
            label: label.to_owned(),
            event_start_ms: now_ms,
            window_start_ms: now_ms.saturating_sub(i64::from(before_s) * 1000),
            event_end_ms: Some(end),
            post_roll_ms: 0,
            max_end_ms: end,
            result: Some("Saved by operator".into()),
            operator: operator.map(str::to_owned),
            station_mode: station_mode.to_owned(),
            provenance: Some(crate::firmware_sim_mode::provenance().to_owned()),
            details: serde_json::json!({"before_s": before_s, "after_s": after_s}),
            materializing: false,
        });
        inner.dirty = true;
        Some(serial)
    }

    /// Captures whose post-roll (plus the flush grace) has passed. Each is
    /// handed out once; `finish` removes it after its files are written.
    pub(crate) fn due(&self, now_ms: i64) -> Vec<Capture> {
        let mut inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        let mut changed = false;
        for capture in inner.captures.iter_mut().filter(|c| !c.materializing) {
            if capture.event_end_ms.is_none() && now_ms >= capture.max_end_ms {
                capture.event_end_ms = Some(capture.max_end_ms);
                capture.post_roll_ms = 0;
                capture.result = Some("Maximum capture duration reached".into());
                changed = true;
            }
            if capture
                .ready_at()
                .is_some_and(|ready| now_ms >= ready.saturating_add(FLUSH_GRACE_MS))
            {
                capture.materializing = true;
                out.push(capture.clone());
            }
        }
        if changed {
            inner.dirty = true;
        }
        out
    }

    /// End every open capture now and drop remaining post-rolls (power off,
    /// reboot). Returns how many captures are pending.
    pub(crate) fn close_all_now(&self, now_ms: i64, result: &str) -> usize {
        let mut inner = self.inner.lock().unwrap();
        for capture in inner.captures.iter_mut() {
            if capture.event_end_ms.is_none() {
                capture.event_end_ms = Some(now_ms);
                capture.result = Some(result.to_owned());
            }
            let end = capture.event_end_ms.unwrap_or(now_ms);
            if end.saturating_add(capture.post_roll_ms) > now_ms {
                capture.post_roll_ms = (now_ms - end).max(0);
            }
        }
        inner.dirty = true;
        inner.captures.len()
    }

    pub(crate) fn finish(&self, serial: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.captures.retain(|c| c.serial != serial);
        inner.saved += 1;
        inner.dirty = true;
    }

    /// A failed copy is retried on the next tick.
    pub(crate) fn retry(&self, serial: u64) {
        if let Some(c) = self
            .inner
            .lock()
            .unwrap()
            .captures
            .iter_mut()
            .find(|c| c.serial == serial)
        {
            c.materializing = false;
        }
    }

    pub(super) fn take_dirty(&self) -> Option<Vec<Capture>> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.dirty {
            return None;
        }
        inner.dirty = false;
        Some(inner.captures.clone())
    }

    /// Resume captures saved before a restart. Run-keyed captures end at the
    /// restart (`interrupted_at_ms`, the last data before it).
    pub(crate) fn restore(&self, mut captures: Vec<Capture>, interrupted_at_ms: i64) {
        let mut inner = self.inner.lock().unwrap();
        for capture in captures.iter_mut() {
            capture.materializing = false;
            if capture.event_end_ms.is_none() && !capture.survives_restart() {
                capture.event_end_ms = Some(interrupted_at_ms);
                capture.result =
                    Some("Interrupted: the station restarted during this event".into());
            }
        }
        inner.next_serial = captures
            .iter()
            .map(|c| c.serial + 1)
            .max()
            .unwrap_or(0)
            .max(inner.next_serial);
        inner.captures.extend(captures);
        inner.dirty = true;
    }
}
