//! WebSocket upgrade, live telemetry coalescing and the frame queue.

use super::*;

/// Query parameters accepted by the authenticated WebSocket endpoint.
#[derive(Deserialize, Default)]
pub(super) struct WsAuthQuery {
    pub(super) token: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct AlertAckRequest {
    pub(super) warning_timestamp_ms: i64,
    pub(super) error_timestamp_ms: i64,
}
pub(super) async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Query(query): Query<WsAuthQuery>,
) -> impl IntoResponse {
    let Some(lease) = state.control_ingress.connection() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Control ingress is closed").into_response();
    };
    let principal = match state
        .auth
        .authorize_token(&state.auth_db, query.token.as_deref(), Permission::ViewData)
        .await
    {
        Ok(principal) => principal,
        Err(err) => {
            lease.finish();
            return auth_failure_response(err);
        }
    };
    if state.control_ingress.is_closed() {
        lease.finish();
        return (StatusCode::SERVICE_UNAVAILABLE, "Control ingress is closed").into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state, query.token, principal, lease))
}
/// Shape of commands sent from the frontend over WebSocket:
/// { "cmd": "Arm" } or { "cmd": "Disarm" }; `{"cmd": "Nitrogen", "confirm":
/// id}` after the operator confirmed the control's `confirm` dialog.
#[derive(Deserialize)]
pub(super) struct WsCommand {
    pub(super) cmd: TelemetryCommand,
    #[serde(default)]
    pub(super) confirm: Option<String>,
}
pub(super) fn new_notification_events(
    history: &[PersistentNotification],
    last_id: &mut u64,
) -> Vec<PersistentNotification> {
    let mut events: Vec<_> = history
        .iter()
        .filter(|n| n.id > *last_id)
        .cloned()
        .collect();
    events.sort_by_key(|n| n.id);
    if let Some(event) = events.last() {
        *last_id = event.id;
    }
    events
}
/// One bounded live display frame. Each stream keeps its recent rows, so a
/// radio burst of several samples reaches the display instead of only the
/// newest one. Raw telemetry remains in DB/recent; a slow browser still cannot
/// queue seconds of frames (per-stream and stream-count caps, frame max age).
#[derive(Default)]
pub(super) struct LatestWsTelemetry {
    pub(super) pending: std::sync::Mutex<Option<PendingWsTelemetry>>,
    pub(super) ready: tokio::sync::Notify,
}
pub(super) struct PendingWsTelemetry {
    pub(super) updated: Instant,
    pub(super) rows: HashMap<(String, String), VecDeque<TelemetryRow>>,
}
pub(super) const WS_LIVE_STREAM_CAP: usize = 1024;
/// Rows kept per stream in one unsent frame. A 250 ms frame of a 40 Hz stream
/// holds ten; anything beyond this is a slow display and keeps the newest.
pub(super) const WS_LIVE_ROWS_PER_STREAM: usize = 32;
pub(super) const WS_LIVE_FRAME_MAX_AGE: StdDuration = StdDuration::from_millis(250);
/// An unsent frame older than `WS_LIVE_FRAME_MAX_AGE` still delivers each
/// stream's newest row up to this age (a write that took this long closes the
/// session anyway): a sparse stream such as the HTFP's 150 ms batches lost its
/// only frame behind one slow write.
pub(super) const WS_LIVE_NEWEST_MAX_AGE: StdDuration = WS_WRITE_TIMEOUT;
pub(super) const WS_WRITE_TIMEOUT: StdDuration = StdDuration::from_secs(2);
impl LatestWsTelemetry {
    pub(super) fn publish(&self, rows: Vec<TelemetryRow>) -> bool {
        let mut slot = self.pending.lock().unwrap();
        let coalesced = slot.is_some();
        let pending = slot.get_or_insert_with(|| PendingWsTelemetry {
            updated: Instant::now(),
            rows: HashMap::new(),
        });
        for row in rows {
            let key = (row.sender_id.clone(), row.data_type.clone());
            if !pending.rows.contains_key(&key) && pending.rows.len() >= WS_LIVE_STREAM_CAP {
                // A hostile/unbounded runtime schema cannot grow the display
                // slot forever. Retire only its oldest telemetry stream.
                if let Some(oldest) = pending
                    .rows
                    .iter()
                    .min_by_key(|(_, rows)| rows.back().map_or(i64::MIN, |row| row.timestamp_ms))
                    .map(|(key, _)| key.clone())
                {
                    pending.rows.remove(&oldest);
                }
            }
            let stream = pending.rows.entry(key).or_default();
            // Older retransmissions cannot roll a stream backward.
            if stream
                .back()
                .is_some_and(|last| row.timestamp_ms < last.timestamp_ms)
            {
                continue;
            }
            if stream.len() >= WS_LIVE_ROWS_PER_STREAM {
                stream.pop_front();
            }
            stream.push_back(row);
        }
        pending.updated = Instant::now();
        drop(slot);
        self.ready.notify_one();
        coalesced
    }
    pub(super) async fn recv(&self) -> (Instant, Vec<TelemetryRow>) {
        loop {
            self.ready.notified().await;
            let frame = self.pending.lock().unwrap().take();
            if let Some(frame) = frame {
                let mut rows: Vec<_> = frame.rows.into_values().flatten().collect();
                rows.sort_by_key(|row| row.timestamp_ms);
                return (frame.updated, rows);
            }
        }
    }
}
pub(super) async fn next_ws_output(
    control: &mut mpsc::Receiver<String>,
    telemetry: &LatestWsTelemetry,
) -> Option<String> {
    loop {
        tokio::select! {
            biased;
            // Ordered warnings, confirmations and state changes never compete
            // for FIFO space with high-rate chart data.
            message = control.recv() => return message,
            (queued, rows) = telemetry.recv() => {
                let age = queued.elapsed();
                if age <= WS_LIVE_FRAME_MAX_AGE {
                    return Some(serde_json::to_string(&WsOutMsg::TelemetryBatch(rows)).unwrap_or_default());
                }
                if age <= WS_LIVE_NEWEST_MAX_AGE {
                    let rows = newest_per_stream(rows);
                    return Some(serde_json::to_string(&WsOutMsg::TelemetryBatch(rows)).unwrap_or_default());
                }
            }
        }
    }
}
/// The newest row of each stream in a frame (rows in timestamp order).
pub(super) fn newest_per_stream(rows: Vec<TelemetryRow>) -> Vec<TelemetryRow> {
    let mut newest: HashMap<(String, String), TelemetryRow> = HashMap::new();
    for row in rows {
        newest.insert((row.sender_id.clone(), row.data_type.clone()), row);
    }
    let mut rows: Vec<_> = newest.into_values().collect();
    rows.sort_by_key(|row| row.timestamp_ms);
    rows
}
/// Frames of one connection waiting behind the one being handled. No operator
/// presses this many buttons before the first is done.
pub(super) const WS_FRAME_QUEUE: usize = 64;
pub(super) type FrameHandler =
    Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;
pub(super) struct QueuedFrame {
    pub(super) lease: crate::control_ingress::Lease,
    pub(super) text: String,
    /// The operator Abort epoch when the frame arrived.
    pub(super) abort_epoch: u64,
}
pub(super) fn ws_command_name(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .get("cmd")?
        .as_str()
        .map(str::to_owned)
}
/// A Launch or phase step that was still waiting when an Abort from the same
/// connection overtook it is the press the Abort was about: never sent.
pub(super) fn overtaken_by_abort(state: &AppState, text: &str, abort_epoch: u64) -> bool {
    if state.manual_abort_intent.epoch() == abort_epoch {
        return false;
    }
    let Some(name) = ws_command_name(text).filter(|name| crate::board_abort::launch_command(name))
    else {
        return false;
    };
    emit_notification_warning(
        state,
        format!("{name} not sent: Abort was pressed after it."),
    );
    true
}
