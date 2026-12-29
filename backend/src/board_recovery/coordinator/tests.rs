#[cfg(not(feature = "firmware_sim"))]
mod normal_automatic_phase {
    include!("tests/normal_automatic_phase_tests.rs");
}
include!("tests/targeted_recovery_tests.rs");
include!("tests/resync_tests.rs");
include!("tests/fc_reset_tests.rs");
include!("tests/concurrent_exchange_tests.rs");
include!("tests/latched_progress_tests.rs");
include!("tests/final_clock_tests.rs");
use super::*;
include!("tests/postmission_stop_reset_native.rs");
include!("tests/queued_fc_preentry_native.rs");
include!("tests/ignition_pair_causal_tests.rs");
include!("tests/ignition_pair_controls.rs");
mod pending_native;
use futures::FutureExt;
use sedsnet::router::{EndpointHandler, Router, RouterConfig, RouterSideOptions};
use std::collections::HashMap;
use tokio::sync::mpsc;

struct Pause {
    entered: tokio::sync::Notify,
    released: tokio::sync::Notify,
}
static AUTH_RECEIVED: Mutex<Option<(usize, Arc<tokio::sync::Notify>)>> = Mutex::new(None);
static RESPONSE: Mutex<Option<(usize, Arc<Pause>)>> = Mutex::new(None);
static FINAL: Mutex<Option<(usize, Arc<Pause>)>> = Mutex::new(None);
static CLOCK_READY: Mutex<Option<(usize, Arc<Pause>)>> = Mutex::new(None);
static CLOCK_MARKER: Mutex<Option<(usize, Arc<Pause>)>> = Mutex::new(None);
static CLOCK_BUSY: Mutex<Option<(usize, Arc<tokio::sync::Notify>)>> = Mutex::new(None);

struct PauseGuard {
    slot: &'static Mutex<Option<(usize, Arc<Pause>)>>,
    key: usize,
    pause: Arc<Pause>,
}
impl PauseGuard {
    fn install(slot: &'static Mutex<Option<(usize, Arc<Pause>)>>, state: &Arc<AppState>) -> Self {
        let key = Arc::as_ptr(state) as usize;
        let pause = Arc::new(Pause {
            entered: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        *slot.lock().unwrap() = Some((key, pause.clone()));
        Self { slot, key, pause }
    }
    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(3), self.pause.entered.notified())
            .await
            .unwrap();
    }
    fn release(&self) {
        self.pause.released.notify_one();
    }
}
impl Drop for PauseGuard {
    fn drop(&mut self) {
        self.release();
        let mut slot = self.slot.lock().unwrap();
        if slot.as_ref().is_some_and(|(key, _)| *key == self.key) {
            *slot = None;
        }
    }
}
async fn pause(slot: &Mutex<Option<(usize, Arc<Pause>)>>, state: &Arc<AppState>) {
    let item = slot
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(key, _)| *key == Arc::as_ptr(state) as usize)
        .map(|(_, pause)| pause.clone());
    if let Some(item) = item {
        item.entered.notify_one();
        item.released.notified().await;
    }
}
pub(super) fn notify_confirm_received(state: &Arc<AppState>) {
    if let Some((key, notify)) = AUTH_RECEIVED.lock().unwrap().as_ref()
        && *key == Arc::as_ptr(state) as usize
    {
        notify.notify_one();
    }
}
pub(super) async fn pause_response(state: &Arc<AppState>) {
    pause(&RESPONSE, state).await;
}
pub(super) async fn pause_finalization(state: &Arc<AppState>) {
    pause(&FINAL, state).await;
}
pub(super) async fn pause_clock_ready(state: &Arc<AppState>) {
    pause(&CLOCK_READY, state).await;
}
pub(super) async fn pause_clock_marker(state: &Arc<AppState>) {
    pause(&CLOCK_MARKER, state).await;
}
pub(super) fn notify_final_clock_busy(state: &Arc<AppState>) {
    if let Some((key, notify)) = CLOCK_BUSY.lock().unwrap().as_ref()
        && *key == Arc::as_ptr(state) as usize
    {
        notify.notify_one();
    }
}
struct Model {
    hardened: bool,
    manual_v1: bool,
    boot: u64,
    epoch: u32,
    state: u8,
    result: u8,
    applied: usize,
    requests: Vec<Packet>,
    seen: HashMap<u64, Vec<u8>>,
    pending_only: bool,
    /// AB/VB/FC firmware: hold the Abort latch and answer PENDING first.
    latched_progress: bool,
    /// The board aborts on its own between its terminal reply and the final
    /// proof QUERY, and its Abort push is lost.
    abort_after_apply: bool,
    fail_result: Option<u8>,
    output_override: Option<u32>,
    fail_first_readback: bool,
    retained_first: Option<(Vec<u8>, u64)>,
    /// AB/VB firmware RESYNC: advertised as bit 7 and applied like RECOVER
    /// to the carried phase, refused when outputs do not read safe.
    resync: bool,
    /// Link latency for recovery-request replies (RECOVER/RESYNC), counted
    /// from the board's first receipt of that nonce. Polls do not shorten it.
    recover_delay: Duration,
    first_receipt: HashMap<u64, WallInstant>,
    /// Replies to this many QUERYs after the board applied a request are
    /// lost on the way back (a radio drop of the final proof).
    lose_proof_replies: usize,
    /// Every QUERY reply is lost (a board that never answers).
    silent_queries: bool,
    /// The board left the network: it answers nothing at all.
    offline: bool,
    /// Link latency for QUERY replies (a radio round trip).
    query_delay: Duration,
    /// Every other QUERY reply is lost, the first included (50% loss).
    lose_alternate_queries: bool,
    queries_seen: usize,
    /// FC firmware RESET_STARTUP_ANY: advertised as bit 7 on the FC and
    /// applied like RECOVER, refused (UNSAFE) while a pulse runs.
    reset_any: bool,
    /// A pyro pulse is running: outputs read back, not safe.
    pulse_active: bool,
}
type NativePeerRouter = Arc<Router>;
struct Link {
    board: Board,
    router: NativePeerRouter,
    host_side: usize,
    board_side: usize,
    outgoing: Arc<Mutex<Vec<Vec<u8>>>>,
    incoming: Arc<Mutex<Vec<Vec<u8>>>>,
    requests: Arc<Mutex<Vec<Packet>>>,
    model: Arc<Mutex<Model>>,
    pending_rx: VecDeque<Vec<u8>>,
    c_bridge: Option<super::c_board_ordering_tests::Bridge>,
    held: Vec<(WallInstant, Packet)>,
}
struct Fixture {
    http: super::super::tests::HttpFixture,
    pump: JoinHandle<()>,
    receiver: JoinHandle<crate::telemetry_task::TelemetryShutdownOutcome>,
    models: Vec<(Board, Arc<Mutex<Model>>)>,
    raw_state_receipts: Arc<Mutex<Vec<Packet>>>,
    incoming_startup: Arc<Mutex<Vec<(Board, Packet)>>>,
    managed_state_receipts: Arc<Mutex<Vec<(Board, Packet)>>>,
    controller_receipts: Arc<Mutex<Vec<Packet>>>,
    ignition_wire_hold: Arc<std::sync::atomic::AtomicU8>,
    /// Ask the pump to re-announce every board's dedicated endpoint, as
    /// real boards do periodically, after a test waits past discovery age.
    rediscover: Arc<std::sync::atomic::AtomicBool>,
    _db: mpsc::Sender<crate::telemetry_db::DbQueueItem>,
    native_peers: Vec<(Board, Arc<Router>)>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let healthy = !self.pump.is_finished() && !self.receiver.is_finished();
        if crate::runtime_mode::is_test_fire() {
            crate::recovery_pending_probe::clear_for_state(&self.http.state);
        }
        self.http.state.request_shutdown();
        self.pump.abort();
        self.receiver.abort();
        if let Some(task) = self
            .http
            .state
            .board_recovery
            .coordinator
            .0
            .lock()
            .unwrap()
            .task
            .take()
        {
            task.abort();
        }
        if !std::thread::panicking() {
            assert!(
                healthy,
                "actual test wire/receiver worker must not terminate silently"
            );
        }
    }
}
async fn body(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
include!("tests/fixture.rs");
include!("tests/mode_reset.rs");

include!("tests/manual_utc.rs");

include!("tests/manual_utc_selection.rs");
include!("tests/untimed_header.rs");

include!("tests/board_abort.rs");

include!("tests/tickets_and_journal.rs");

include!("tests/reset_all.rs");
include!("tests/fc_hold_reset_all.rs");
include!("tests/prepare_proofs.rs");

include!("tests/first_uncertainty.rs");

include!("tests/pending_next_epoch_coordinator_tests.rs");

include!("tests/readonly_queries.rs");

mod readonly_busy {
    use super::*;
    include!("tests/readonly_busy_tests.rs");
}
