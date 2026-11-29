//! Feed filters, rows, counters and the catalog.

use super::*;

impl Filter {
    /// Request filters intersected with the token scope: a row must pass
    /// both, so a request can only narrow what its token allows.
    pub(crate) fn from_query(
        query: &BTreeMap<String, String>,
        scope: Option<&StreamScope>,
    ) -> Result<Self, String> {
        let types = parse_list(query.get("types"), "types", true)?;
        let senders = parse_list(query.get("senders"), "senders", false)?;
        let mut max_hz = match query.get("max_hz") {
            None => DEFAULT_MAX_HZ,
            Some(raw) => {
                let hz: f64 = raw
                    .trim()
                    .parse()
                    .map_err(|_| "max_hz must be a number".to_string())?;
                if !(hz.is_finite() && (MIN_MAX_HZ..=MAX_MAX_HZ).contains(&hz)) {
                    return Err(format!("max_hz must be {MIN_MAX_HZ}-{MAX_MAX_HZ}"));
                }
                hz
            }
        };
        let max_rows_per_s = match query.get("max_rows_per_s") {
            None => DEFAULT_MAX_ROWS_PER_S,
            Some(raw) => {
                let n: u32 = raw
                    .trim()
                    .parse()
                    .map_err(|_| "max_rows_per_s must be a whole number".to_string())?;
                if !(1..=MAX_MAX_ROWS_PER_S).contains(&n) {
                    return Err(format!("max_rows_per_s must be 1-{MAX_MAX_ROWS_PER_S}"));
                }
                n
            }
        };
        if let Some(cap) = scope.and_then(|s| s.max_hz) {
            max_hz = max_hz.min(cap);
        }
        Ok(Self {
            types,
            senders,
            scope_types: scope.map(|s| s.types.clone()).unwrap_or_default(),
            scope_senders: scope.map(|s| s.senders.clone()).unwrap_or_default(),
            max_hz,
            max_rows_per_s,
        })
    }

    pub(crate) fn admits(&self, data_type: &str, sender: &str) -> bool {
        !denied(data_type)
            && type_list_matches(&self.scope_types, data_type)
            && type_list_matches(&self.types, data_type)
            && list_matches(&self.scope_senders, sender)
            && list_matches(&self.senders, sender)
    }
}
// ---------------------------------------------------------------------------
// Rows

/// One decoded row as the feed sends it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct RowOut {
    pub ty: &'static str,
    pub seq: u64,
    pub data_type: String,
    pub sender: String,
    pub received_ms: i64,
    pub source_ms: Option<i64>,
    pub network_ms: Option<i64>,
    pub values: Vec<Option<f32>>,
    /// ADC over-range bits of `values` (null there); omitted when 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub over_range: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub over_range_low: u32,
    pub fields: &'static [&'static str],
    pub units: &'static [&'static str],
    pub provenance: &'static str,
}
pub(super) fn is_zero(value: &u32) -> bool {
    *value == 0
}
/// The whole station runs on simulated firmware or the internal flight sim.
pub(crate) fn station_simulated() -> bool {
    crate::firmware_sim_mode::enabled()
        || crate::flight_sim_runtime::enabled()
        || crate::flight_sim::sim_mode_enabled()
}
/// `sim` for a simulated station, `replay` for the FC's integrated ground
/// test replay of recorded flight data (`SIM_*` rows, and FC flight states
/// while the FC flies a replay), otherwise `live`.
pub(crate) fn provenance(state: &AppState, data_type: &str, sender: &str) -> &'static str {
    if station_simulated() {
        "sim"
    } else if data_type.starts_with("SIM_")
        || (data_type == "FLIGHT_STATE"
            && crate::types::canonical_sender_id(sender) == "FC"
            && state.igt.simulated())
    {
        "replay"
    } else {
        "live"
    }
}
pub(super) fn network_now(state: &AppState) -> Option<i64> {
    state
        .topology_router
        .get()
        .and_then(|router| router.network_time_ms())
        .and_then(|ms| i64::try_from(ms).ok())
}
pub(super) fn row_out(state: &AppState, row: &TelemetryRow) -> RowOut {
    let (fields, units) = schema(&row.data_type);
    RowOut {
        ty: "row",
        seq: 0,
        data_type: row.data_type.clone(),
        sender: row.sender_id.clone(),
        received_ms: row.timestamp_ms,
        source_ms: crate::telemetry_provenance::source(row),
        network_ms: network_now(state),
        values: row.values.clone(),
        over_range: row.over_range,
        over_range_low: row.over_range_low,
        fields,
        units,
        provenance: provenance(state, &row.data_type, &row.sender_id),
    }
}
// ---------------------------------------------------------------------------
// Per-connection rate caps and backpressure

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Counters {
    pub sent: u64,
    pub dropped_rate_cap: u64,
    pub dropped_backpressure: u64,
    pub lagged: u64,
}
#[derive(Default)]
pub(super) struct Slot {
    pub(super) last_emit: Option<Instant>,
    pub(super) held: Option<RowOut>,
}
/// Rate gate and bounded outbox of one connection. The broadcast reader
/// offers rows; the writer takes them. A slow writer only drops this
/// connection's oldest rows: ingest and other clients never wait.
pub(crate) struct Feed {
    pub(super) inner: Mutex<FeedInner>,
}
pub(super) struct FeedInner {
    pub(super) filter: Filter,
    pub(super) min_interval: Duration,
    pub(super) slots: HashMap<(String, String), Slot>,
    pub(super) tokens: f64,
    pub(super) refilled: Option<Instant>,
    pub(super) queue: VecDeque<RowOut>,
    pub(super) cap: usize,
    pub(super) seq: u64,
    pub(super) counters: Counters,
}
impl Feed {
    pub(crate) fn new(filter: Filter, cap: usize) -> Self {
        let min_interval = Duration::from_secs_f64(1.0 / filter.max_hz);
        let tokens = filter.max_rows_per_s as f64;
        Self {
            inner: Mutex::new(FeedInner {
                filter,
                min_interval,
                slots: HashMap::new(),
                tokens,
                refilled: None,
                queue: VecDeque::new(),
                cap: cap.max(1),
                seq: 0,
                counters: Counters::default(),
            }),
        }
    }

    pub(crate) fn admits(&self, data_type: &str, sender: &str) -> bool {
        self.inner.lock().unwrap().filter.admits(data_type, sender)
    }

    /// Per-stream cap: a row passes when at least `1/max_hz` has elapsed
    /// since that stream's last passed row. Otherwise it is held, replacing
    /// (and counting as dropped) any older held row; the held row is sent
    /// when the window opens ([`Feed::release`]). So the newest value of a
    /// capped stream is never lost, only delayed by at most `1/max_hz`.
    pub(crate) fn offer(&self, row: RowOut, now: Instant) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.filter.admits(&row.data_type, &row.sender) {
            return;
        }
        let key = (row.data_type.clone(), row.sender.clone());
        if !inner.slots.contains_key(&key) && inner.slots.len() >= MAX_STREAMS {
            inner.emit(row, now);
            return;
        }
        let interval = inner.min_interval;
        let slot = inner.slots.entry(key.clone()).or_default();
        let open = slot
            .last_emit
            .is_none_or(|at| now.saturating_duration_since(at) >= interval);
        if open {
            let replaced = slot.held.take().is_some();
            slot.last_emit = Some(now);
            if replaced {
                inner.counters.dropped_rate_cap += 1;
            }
            inner.emit(row, now);
        } else if slot.held.replace(row).is_some() {
            inner.counters.dropped_rate_cap += 1;
        }
    }

    /// Sends held rows whose stream window has opened.
    pub(crate) fn release(&self, now: Instant) {
        let mut inner = self.inner.lock().unwrap();
        let interval = inner.min_interval;
        let mut due = Vec::new();
        for slot in inner.slots.values_mut() {
            if slot.held.is_some()
                && slot
                    .last_emit
                    .is_none_or(|at| now.saturating_duration_since(at) >= interval)
            {
                slot.last_emit = Some(now);
                due.extend(slot.held.take());
            }
        }
        due.sort_by_key(|row| row.received_ms);
        for row in due {
            inner.emit(row, now);
        }
    }

    pub(crate) fn take(&self) -> Vec<RowOut> {
        let mut inner = self.inner.lock().unwrap();
        let rows: Vec<RowOut> = inner.queue.drain(..).collect();
        inner.counters.sent += rows.len() as u64;
        rows
    }

    pub(crate) fn note_lagged(&self, missed: u64) {
        self.inner.lock().unwrap().counters.lagged += missed;
    }

    pub(crate) fn counters(&self) -> Counters {
        self.inner.lock().unwrap().counters
    }

    pub(crate) fn queued(&self) -> usize {
        self.inner.lock().unwrap().queue.len()
    }
}
impl FeedInner {
    /// Total cap: a token bucket of `max_rows_per_s` (burst one second).
    /// Then the bounded queue: when full the OLDEST queued row is dropped.
    /// Sequence numbers are taken here, so a gap in `seq` is a row lost to
    /// backpressure (rate-cap drops never take a number).
    pub(super) fn emit(&mut self, mut row: RowOut, now: Instant) {
        let rate = self.filter.max_rows_per_s as f64;
        if let Some(at) = self.refilled {
            self.tokens =
                (self.tokens + now.saturating_duration_since(at).as_secs_f64() * rate).min(rate);
        }
        self.refilled = Some(now);
        if self.tokens < 1.0 {
            self.counters.dropped_rate_cap += 1;
            return;
        }
        self.tokens -= 1.0;
        self.seq += 1;
        row.seq = self.seq;
        if self.queue.len() >= self.cap {
            self.queue.pop_front();
            self.counters.dropped_backpressure += 1;
        }
        self.queue.push_back(row);
    }
}
// ---------------------------------------------------------------------------
// Catalog (one task for the whole station)

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct CatalogEntry {
    pub data_type: String,
    pub sender: String,
    pub rows: u64,
    /// Rows per second over the last five whole seconds.
    pub rate_hz: f64,
    pub last_received_ms: i64,
    pub last_source_ms: Option<i64>,
    pub values: Vec<Option<f32>>,
    pub fields: &'static [&'static str],
    pub units: &'static [&'static str],
    pub provenance: &'static str,
}
pub(super) struct Stat {
    pub(super) entry: CatalogEntry,
    /// (whole second since `Catalog::epoch`, rows in it), newest last.
    pub(super) seconds: VecDeque<(u64, u32)>,
}
pub(crate) struct Catalog {
    pub(super) epoch: Instant,
    pub(super) streams: Mutex<BTreeMap<(String, String), Stat>>,
}
pub(super) const RATE_WINDOW_S: u64 = 5;
impl Catalog {
    pub(crate) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            streams: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn observe(&self, row: &RowOut, now: Instant) {
        let second = now.saturating_duration_since(self.epoch).as_secs();
        let mut streams = self.streams.lock().unwrap();
        let key = (row.data_type.clone(), row.sender.clone());
        if !streams.contains_key(&key) && streams.len() >= MAX_STREAMS {
            return;
        }
        let stat = streams.entry(key).or_insert_with(|| Stat {
            entry: CatalogEntry {
                data_type: row.data_type.clone(),
                sender: row.sender.clone(),
                rows: 0,
                rate_hz: 0.0,
                last_received_ms: row.received_ms,
                last_source_ms: None,
                values: Vec::new(),
                fields: row.fields,
                units: row.units,
                provenance: row.provenance,
            },
            seconds: VecDeque::new(),
        });
        stat.entry.rows += 1;
        stat.entry.last_received_ms = row.received_ms;
        stat.entry.last_source_ms = row.source_ms;
        stat.entry.values = row.values.clone();
        stat.entry.provenance = row.provenance;
        match stat.seconds.back_mut() {
            Some((s, n)) if *s == second => *n += 1,
            _ => stat.seconds.push_back((second, 1)),
        }
        while stat
            .seconds
            .front()
            .is_some_and(|(s, _)| *s + RATE_WINDOW_S + 1 < second)
        {
            stat.seconds.pop_front();
        }
    }

    pub(crate) fn snapshot(&self, filter: &Filter, now: Instant) -> Vec<CatalogEntry> {
        let second = now.saturating_duration_since(self.epoch).as_secs();
        let streams = self.streams.lock().unwrap();
        streams
            .values()
            .filter(|stat| filter.admits(&stat.entry.data_type, &stat.entry.sender))
            .map(|stat| {
                // The five whole seconds before the current one.
                let rows: u32 = stat
                    .seconds
                    .iter()
                    .filter(|(s, _)| *s < second && *s + RATE_WINDOW_S >= second)
                    .map(|(_, n)| *n)
                    .sum();
                let mut entry = stat.entry.clone();
                entry.rate_hz = (rows as f64 / RATE_WINDOW_S as f64 * 100.0).round() / 100.0;
                entry
            })
            .collect()
    }
}
pub(super) static CATALOG: OnceLock<Arc<Catalog>> = OnceLock::new();
pub(super) fn global_catalog() -> &'static Arc<Catalog> {
    CATALOG.get_or_init(|| Arc::new(Catalog::new()))
}
