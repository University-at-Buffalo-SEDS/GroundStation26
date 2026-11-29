//! Persistent desired drive plus nonce-correlated board confirmation.
//! Delivery ACKs and timed electrical cycles never certify mechanical position.
#[cfg(test)]
pub(crate) mod http_tests;
mod motion_journal;
mod motion_wire;
#[cfg(test)]
mod progress_tests;
#[cfg(test)]
mod refresh_tests;
mod set_resend;
#[cfg(test)]
mod set_resend_tests;
mod wire;

use crate::{
    auth::Permission,
    state::AppState,
    types::{Board, FlightState},
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sedsnet::packet::Packet;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) use set_resend::{
    note_drive_stream_retired, service as service_drive_set, take_give_up as take_drive_set_give_up,
};
use std::{
    collections::VecDeque,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
pub(crate) use wire::setting_identity;
use wire::{Mode, Request, Status};

const REQUEST_TYPE: &str = "AB_FILL_DRIVE_SETTINGS";
const STATUS_TYPE: &str = "AB_FILL_DRIVE_STATUS";
pub(crate) const FRESH_MS: u64 = 5_000;
const REQUEST_TTL: u64 = 5_000;

#[derive(Clone, Copy)]
struct Moment {
    wall: Instant,
    model: Option<u64>,
}
impl Moment {
    fn now() -> Self {
        Self {
            wall: Instant::now(),
            model: crate::simulation_clock_ms(),
        }
    }
    fn age(self) -> Option<u64> {
        let now = Self::now();
        match (now.model, self.model) {
            (Some(now), Some(then)) => now.checked_sub(then),
            (None, None) => now
                .wall
                .checked_duration_since(self.wall)
                .map(|d| d.as_millis().min(u64::MAX as u128) as u64),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Desired {
    version: u8,
    mode: u8,
    revision: u64,
    source_ms: u64,
    /// Time-base epoch of `source_ms` (files written before SEDSnet 6 read
    /// as epoch 0).
    #[serde(default)]
    source_epoch: u16,
}
impl Default for Desired {
    fn default() -> Self {
        Self {
            version: 1,
            mode: 0,
            revision: 0,
            source_ms: 0,
            source_epoch: 0,
        }
    }
}
impl Desired {
    fn source(&self) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(self.source_epoch, self.source_ms as i64)
    }
    fn load(path: &Path) -> Result<Option<Self>, String> {
        match fs::read(path) {
            Ok(bytes) => {
                let value: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| "Saved drive configuration is invalid")?;
                if value.version != 1 || Mode::decode(value.mode).is_none() {
                    return Err("Saved drive configuration is unsupported".into());
                }
                Ok(Some(value))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("Saved drive configuration could not be read".into()),
        }
    }
    fn save(self, path: &Path, nonce: u64) -> Result<(), String> {
        #[cfg(test)]
        http_tests::save_hook(path, false)?;
        let parent = path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(|_| "Cannot create drive configuration directory")?;
        let temporary = path.with_extension(format!("{nonce:016x}.tmp"));
        let result = (|| {
            let bytes = serde_json::to_vec_pretty(&self)
                .map_err(|_| "Cannot encode drive configuration")?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|_| "Cannot create drive configuration")?;
            file.write_all(&bytes)
                .map_err(|_| "Cannot write drive configuration")?;
            file.sync_all()
                .map_err(|_| "Cannot persist drive configuration")?;
            fs::rename(&temporary, path).map_err(|_| "Cannot replace drive configuration")?;
            #[cfg(test)]
            http_tests::save_hook(path, true)?;
            #[cfg(unix)]
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| "Cannot persist drive configuration directory")?;
            Ok::<(), String>(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

struct Context {
    request: Request,
    sent: Moment,
    complete: bool,
    recovery_generation: u64,
    desired_revision: u64,
}
struct Observation {
    value: Status,
    after: Moment,
    recovery_generation: u64,
}
struct MotionQuery {
    nonce: u64,
    sent: Moment,
    complete: bool,
    generation: u64,
    mode_revision: u64,
}
struct MotionObservation {
    value: motion_wire::MotionStatus,
    after: Moment,
    received: Instant,
    generation: u64,
    mode_revision: u64,
}
/// Testing mode only; always `None` in other modes.
#[derive(Clone, Copy)]
struct ModeledRetraction {
    source: u64,
    started: Instant,
    generation: u64,
    manual_epoch: u64,
    observed_manual_epoch: u64,
    mode_revision: u64,
}
struct Inner {
    desired: Desired,
    modeled_retraction: Option<ModeledRetraction>,
    durable: bool,
    storage_error: Option<String>,
    requests: VecDeque<Context>,
    observed: Option<Observation>,
    motion_queries: VecDeque<MotionQuery>,
    motion_observed: Option<MotionObservation>,
    post_motion_query_record: Option<motion_journal::Record>,
    settings_busy: bool,
    pending_setting: Option<u64>,
    last_motion_stamp: u64,
    last_motion_epoch: u16,
    message: String,
    /// The last retraction this station started that never reached the
    /// actuator, for the QD control's failed state.
    retract_failure: Option<RetractFailure>,
    /// When this station put its latest retraction on the network.
    retract_sent: Option<RetractSent>,
    /// The latest drive change, followed until the actuator confirms it.
    set_track: Option<set_resend::SetTrack>,
}
#[derive(Clone, Copy)]
struct RetractSent {
    at: Instant,
    mode: u8,
    mode_revision: u64,
    generation: u64,
}
#[derive(Clone)]
struct RetractFailure {
    at: Instant,
    message: String,
}
impl Inner {
    fn last_motion(&self) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(self.last_motion_epoch, self.last_motion_stamp as i64)
    }
}
pub(crate) struct Runtime {
    issuer: u64,
    path: PathBuf,
    inner: Mutex<Inner>,
    // Only settings workers take this mutex. SDK ingress and snapshots never
    // wait on filesystem IO, and all inner locks are released before IO.
    settings_gate: Mutex<()>,
    motion_journal: motion_journal::Journal,
}
impl Default for Runtime {
    fn default() -> Self {
        let issuer = rand::random::<u64>().max(1);
        let path = std::env::var_os("GS_ACTUATOR_PLUMBING_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if cfg!(test) {
                    std::env::temp_dir().join(format!(
                        "gs-plumbing-{}-{issuer:016x}/drive.json",
                        std::process::id()
                    ))
                } else {
                    PathBuf::from("backend/data/actuator_plumbing.json")
                }
            });
        let loaded = Desired::load(&path);
        let (desired, durable, storage_error) = match loaded {
            Ok(Some(value)) => (value, true, None),
            Ok(None) => (Desired::default(), false, None),
            Err(error) => (Desired::default(), false, Some(error)),
        };
        Self {
            issuer,
            motion_journal: motion_journal::Journal::new(path.with_extension("motion.json")),
            path,
            settings_gate: Mutex::new(()),
            inner: Mutex::new(Inner {
                desired,
                modeled_retraction: None,
                durable,
                storage_error,
                requests: VecDeque::new(),
                observed: None,
                motion_queries: VecDeque::new(),
                motion_observed: None,
                post_motion_query_record: None,
                settings_busy: false,
                pending_setting: None,
                last_motion_stamp: 0,
                last_motion_epoch: 0,
                message: "Query the actuator for its saved drive selection.".into(),
                retract_failure: None,
                retract_sent: None,
                set_track: None,
            }),
        }
    }
}

impl Runtime {
    pub(crate) fn motion_worker_pending(&self) -> bool {
        self.motion_journal.pending()
    }
    pub(crate) fn begin_settings(&self) {
        self.inner.lock().unwrap().settings_busy = true;
    }
}
struct SettingsBusy<'a>(&'a Runtime);
impl Drop for SettingsBusy<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().settings_busy = false;
    }
}

/// Local application provenance; this is never an SDK packet field.
#[derive(Clone, Copy, Debug)]
pub struct MotionOrigin {
    pub(crate) source_ms: Option<u64>,
    /// Time-base epoch of `source_ms` / `fallback_ms`.
    source_epoch: u16,
    fallback_ms: u64,
    revision: u64,
    backend: u64,
}
pub(crate) fn capture_motion_origin(
    state: &AppState,
    command: &crate::types::TelemetryCommand,
) -> Option<MotionOrigin> {
    if !matches!(command, crate::types::TelemetryCommand::RetractPlumbing) {
        return None;
    }
    // Freeze the selected-mode context before the existing SDK clock call.
    // A mode commit while that call waits must invalidate this original intent.
    let revision = state.plumbing_drive.inner.lock().unwrap().desired.revision;
    let router = state.topology_router.get();
    let stamp = router.and_then(|r| crate::system_clock::required_control_network_stamp(r).ok());
    let source_ms = stamp.map(|s| s.ms as u64);
    Some(MotionOrigin {
        source_ms,
        source_epoch: stamp
            .map_or_else(|| router.map_or(0, |r| r.network_time_epoch()), |s| s.epoch),
        fallback_ms: source_ms.unwrap_or_else(crate::telemetry_task::get_current_timestamp_ms),
        revision,
        backend: state.plumbing_drive.issuer,
    })
}
pub(crate) fn capture_remote_motion_origin(state: &AppState, source_ms: u64) -> MotionOrigin {
    let revision = state.plumbing_drive.inner.lock().unwrap().desired.revision;
    // A proxied station stamp is in the network's current time base.
    MotionOrigin {
        source_ms: Some(source_ms),
        source_epoch: state
            .topology_router
            .get()
            .map_or(0, |r| r.network_time_epoch()),
        fallback_ms: source_ms,
        revision,
        backend: state.plumbing_drive.issuer,
    }
}
/// Prepare original motion provenance outside final Stop/board admission.
/// Settings publish their busy flag under the shared RAM admission boundary.
fn motion_stamp(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
) -> Result<crate::network_stamp::Stamp, String> {
    let fallback = crate::system_clock::control_packet_stamp(router);
    let stamp = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        motion_ready_inner(state, &inner)?;
        let explicit = inner.desired.revision != 0 || inner.desired.mode != 0 || inner.durable;
        if let Some(context) = origin {
            if context.backend != state.plumbing_drive.issuer
                || context.revision != inner.desired.revision
            {
                return Err(
                    "Drive changed after this motion was requested; submit a fresh motion command."
                        .into(),
                );
            }
        } else if explicit {
            return Err("This motion lacks original drive context; use an updated primary or recovery station and submit a fresh command.".into());
        }
        let stamp = origin
            .and_then(|context| {
                context
                    .source_ms
                    .map(|ms| crate::network_stamp::Stamp::new(context.source_epoch, ms as i64))
            })
            .or_else(|| {
                (!explicit).then(|| {
                    origin.map_or(fallback, |context| {
                        crate::network_stamp::Stamp::new(
                            context.source_epoch,
                            context.fallback_ms as i64,
                        )
                    })
                })
            })
            .ok_or("Original network UTC is required for the selected drive.")?;
        // Ordered and aged as network stamps (epoch, timestamp), so a motion
        // after a network clock step back is newer than the drive selection.
        if explicit
            && (stamp <= inner.desired.source()
                || !crate::network_stamp::is_fresh_on(router, stamp, REQUEST_TTL, 1_000))
        {
            return Err(
                "Motion predates the drive selection or has expired; submit a fresh command."
                    .into(),
            );
        }
        stamp
    };
    Ok(stamp)
}
pub(crate) fn validated_motion_stamp(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
) -> Result<u64, String> {
    motion_stamp(state, router, origin).map(|stamp| stamp.ms as u64)
}
pub(crate) fn validate_motion_origin(
    state: &AppState,
    origin: Option<MotionOrigin>,
) -> Result<(), String> {
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable for plumbing motion")?;
    motion_stamp(state, router, origin).map(|_| ())
}
struct MotionWorkerReservation(Arc<AppState>);
impl Drop for MotionWorkerReservation {
    fn drop(&mut self) {
        self.0.plumbing_drive.motion_journal.finish();
        self.0.board_abort.changed.notify_one();
    }
}
/// Scheduling is bounded RAM admission. Only the owned blocking worker writes
/// the journal, and durable readback precedes any SDK motion ownership.
pub(crate) fn schedule_motion_under_dispatch(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
    logged: bool,
    ticket: crate::gse::LaunchAdmission,
) -> Result<(), String> {
    let handle = tokio::runtime::Handle::try_current().map_err(|_| "Motion worker unavailable")?;
    let source = motion_stamp(state, router, origin)?;
    let (mode, mode_revision, boot, epoch) = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        let proof = inner
            .motion_observed
            .as_ref()
            .filter(|row| {
                row.after.wall.elapsed().as_millis()
                    <= crate::sim_freshness::wall_ms(FRESH_MS) as u128
                    && row.generation == crate::gse::automatic_generation(state)
                    && row.mode_revision == inner.desired.revision
                    && row.value.setting.ready()
                    && !row.value.setting.busy
                    && row.value.setting.mode.map(|m| m as u8) == Some(inner.desired.mode)
            })
            .ok_or("Refreshing actuator retraction status; try again shortly.")?;
        (
            inner.desired.mode,
            inner.desired.revision,
            proof.value.setting.generation,
            proof.value.setting.epoch,
        )
    };
    let safe = crate::board_recovery::actuator_cached_motion_safe_proof(state)
        .filter(|proof| {
            proof.boot == boot
                && proof.epoch == epoch
                && match mode {
                    0 => proof.outputs & !16 == 0,
                    2 => proof.outputs == 0,
                    _ => false,
                }
        })
        .ok_or("Fresh same-boot actuator safe-state proof is required before retraction.")?;
    let (generation, manual_epoch, observed_manual_epoch) = ticket.original_ownership();
    let record = motion_journal::Record {
        version: 1,
        original_utc_ms: source.ms as u64,
        original_epoch: source.epoch,
        mode,
        mode_revision,
        boot: safe.boot,
        epoch: safe.epoch,
        generation,
        manual_epoch,
        observed_manual_epoch,
    };
    let origin = origin.or(Some(MotionOrigin {
        source_ms: Some(source.ms as u64),
        source_epoch: source.epoch,
        fallback_ms: source.ms as u64,
        revision: mode_revision,
        backend: state.plumbing_drive.issuer,
    }));
    if !record.valid() {
        return Err("Retraction requires finite original UTC, identity and Stop epochs".into());
    }
    if !crate::gse::reserve_plumbing_worker_under_dispatch(state, ticket, || {
        state.plumbing_drive.motion_journal.reserve()
    }) {
        return Err("Retraction journal is closed/busy or original admission changed. Inspect status before an explicit retry.".into());
    }
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        inner.retract_failure = None;
        inner.retract_sent = None;
    }
    let state = state.clone();
    let reservation = MotionWorkerReservation(state.clone());
    handle.spawn_blocking(move || {
        let _reservation = reservation;
        let result = (|| -> Result<(),String> {
            let _claim = crate::gse::claim_operator_dispatch(&state,generation)
                .ok_or("Recovery closed admission before the retraction worker started")?;
            crate::gse::with_motion_context(&state,ticket,||()).map_err(str::to_owned)?;
            state.plumbing_drive.motion_journal.write_pending(&record)?;
            let router=state.topology_router.get().ok_or("Telemetry router unavailable")?;
            // Sender, clock/schema lookup, endpoints, allocation and Packet ID
            // are prepared outside every final Stop/board admission mutex.
            let prepared = prepare_motion_packet(&state,router,origin,logged)?;
            if prepared.packet.timestamp()!=record.original_utc_ms || prepared.packet.time_epoch()!=record.original_epoch {
                return Err("Original retraction timestamp changed; no motion sent".into());
            }
            let deadline = prepared.deadline;
            #[cfg(test)]
            crate::gse::nonwaiting_admission_tests::record_prepared_packet(&state, &prepared.packet);
            let mut queued = router.prepare_tx_queue(prepared.packet)
                .map_err(|failure| format!("Motion preparation refused: {}", failure.error))?;
            let retry_started = Instant::now();
            let retry_budget = std::time::Duration::from_millis(100);
            let blocked = crate::telemetry_schema::types::ABORT;
            let mut first_attempt = true;
            loop {
                if Instant::now() > deadline {
                    return Err("Original retraction deadline expired; no motion sent".into());
                }
                let attempt: Result<Result<(), sedsnet::router::TryQueuedPacketError>, String> = crate::gse::with_prepared_motion_admission(&state,ticket,first_attempt,|| {
                    if state.local_flight_state_snapshot() as u8 >= 7 {
                        return Err("Launch superseded the retraction worker; no motion sent".into());
                    }
                    {
                        let inner=state.plumbing_drive.inner.lock().unwrap();
                        if inner.desired.revision!=record.mode_revision || inner.desired.mode!=record.mode
                            ||inner.settings_busy||inner.pending_setting.is_some()||inner.storage_error.is_some()
                            ||Instant::now()>deadline
                        {return Err("Original drive context expired before SDK admission; no motion sent".into());}
                    }
                    #[cfg(test)]
                    if let Some(error) = http_tests::injected_motion_admission_refusal(&state) {
                        return Ok(Err(error));
                    }
                    Ok(router.try_tx_queue_unless_pending_reliable_type(&mut queued, blocked))
                }).map_err(str::to_owned)?;
                first_attempt = false;
                match attempt? {
                    Ok(()) => break,
                    Err(contention @ (sedsnet::router::TryQueuedPacketError::CoreBusy
                        | sedsnet::router::TryQueuedPacketError::SchemaBusy)) => {
                        #[cfg(test)]
                        if contention == sedsnet::router::TryQueuedPacketError::CoreBusy {
                            crate::gse::motion_core_busy_refused_for_test(&state);
                        }
                        let remaining = retry_budget.checked_sub(retry_started.elapsed())
                            .and_then(|budget| deadline.checked_duration_since(Instant::now()).map(|life| budget.min(life)))
                            .filter(|left| !left.is_zero())
                            .ok_or_else(|| format!("Motion SDK admission remained {contention:?} through the original contention budget; no SDK owner was created"))?;
                        // All dispatch/board/Stop guards were dropped above.
                        // Retain THIS exact prepared Packet, identity and ticket.
                        std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
                    }
                    Err(error) => return Err(format!("Motion SDK admission refused: {error:?}; no SDK owner was created")),
                }
            }
            {
                let mut inner=state.plumbing_drive.inner.lock().unwrap();
                if record.original() > inner.last_motion() {
                    inner.last_motion_stamp=record.original_utc_ms;
                    inner.last_motion_epoch=record.original_epoch;
                }
                inner.retract_sent=Some(RetractSent{at:Instant::now(),mode:record.mode,
                    mode_revision:record.mode_revision,generation:record.generation});
            }
            crate::telemetry_task::flush_command_tx(router,"Durable original retraction intent");
            schedule_post_motion_queries(state.clone(),record.clone());
            Ok(())
        })();
        if let Err(error)=result {
            state.plumbing_drive.inner.lock().unwrap().retract_failure =
                Some(RetractFailure { at: Instant::now(), message: format!("Retraction was not sent: {error}") });
            crate::web::emit_notification_warning(&state,format!("Retraction was not confirmed: {error}. Launch remains inhibited; inspect status before an explicit retry."));
        }
    });
    Ok(())
}
/// At most two read-only observations per admitted original intent. No lease
/// survives either sleep, and neither a reply nor an estimate queues motion.
fn schedule_post_motion_queries(state: Arc<AppState>, record: motion_journal::Record) {
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.post_motion_query_record.as_ref() == Some(&record) {
            return;
        }
        inner.post_motion_query_record = Some(record.clone());
    }
    tokio::spawn(async move {
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if !post_motion_query_current(&state, &record) {
                return;
            }
            let Some(_claim) = crate::gse::claim_operator_dispatch(&state, record.generation)
            else {
                return;
            };
            if !post_motion_query_current(&state, &record) {
                return;
            }
            let _ = request_motion_query(&state);
        }
    });
}
fn post_motion_query_current(state: &AppState, record: &motion_journal::Record) -> bool {
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
        || record.generation != crate::gse::automatic_generation(state)
        || record.manual_epoch != state.manual_abort_intent.epoch()
        || record.observed_manual_epoch != state.deferred_abort.manual_epoch()
        || crate::gse::manual_stop_pending(state)
    {
        return false;
    }
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.post_motion_query_record.as_ref() == Some(record)
        && inner.desired.revision == record.mode_revision
        && inner.desired.mode == record.mode
        && !inner.settings_busy
        && inner.pending_setting.is_none()
        && inner.storage_error.is_none()
}
struct PreparedMotion {
    packet: Packet,
    deadline: Instant,
}
fn prepare_motion_packet(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
    logged: bool,
) -> Result<PreparedMotion, String> {
    let stamp = motion_stamp(state, router, origin)?;
    // Its age on the network clock, translated across any step.
    let age = match crate::network_stamp::age_on(router, stamp) {
        sedsnet::timesync::NetworkStampAge::Age(age) => age,
        sedsnet::timesync::NetworkStampAge::NewerEpoch { since_ms } => since_ms as i64,
        _ => i64::MAX,
    };
    if stamp.ms <= 0 || age > REQUEST_TTL as i64 || age < -1_000 {
        return Err("Original retraction UTC expired; submit a fresh explicit request".into());
    }
    let kind = crate::telemetry_schema::data_type("ACTUATOR_COMMAND");
    let endpoints: Arc<[sedsnet::config::DataEndpoint]> = if logged {
        sedsnet::endpoints_from_datatype(kind)
    } else {
        Arc::from([
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
        ])
    };
    let packet = Packet::new(
        kind,
        &endpoints,
        &router.sender(),
        stamp.ms as u64,
        Arc::from([crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8]),
    )
    .map_err(|e| e.to_string())?
    .with_time_epoch(stamp.epoch);
    let remaining = REQUEST_TTL.saturating_sub(age.max(0) as u64);
    Ok(PreparedMotion {
        packet,
        deadline: Instant::now() + std::time::Duration::from_millis(remaining),
    })
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":message.into()}))).into_response()
}
fn primary(state: &AppState) -> bool {
    !crate::rrls::is_rrls()
        && state
            .topology_router
            .get()
            .is_some_and(|r| r.sender().as_ref() == "GS")
}
fn fresh(state: &AppState, observation: &Observation) -> bool {
    observation.recovery_generation == crate::gse::automatic_generation(state)
        && observation.after.age().is_some_and(|age| age <= FRESH_MS)
        && !matches!(observation.value.generation, 0 | u64::MAX)
        && !matches!(observation.value.epoch, 0 | u32::MAX)
}
fn configuration_state(state: &AppState) -> bool {
    matches!(
        state.local_flight_state_snapshot(),
        FlightState::Startup | FlightState::Idle
    )
}
fn view(state: &AppState, commands: bool) -> Value {
    let is_primary = primary(state);
    let idle = configuration_state(state);
    let proof = crate::board_recovery::actuator_configuration_proof(state);
    let retraction = retraction_gate(state);
    let history_fault = state.plumbing_drive.motion_journal.fault_context();
    let inner = state.plumbing_drive.inner.lock().unwrap();
    let observed = inner.observed.as_ref();
    let valid = observed.is_some_and(|row| fresh(state, row));
    let board = observed.map(|row| {let s=row.value;json!({
        "mode":s.mode.map(Mode::name),"generation":format!("{:016x}",s.generation),"epoch":s.epoch,
        "fresh":fresh(state,row),"ready":s.ready(),"age_ms":row.after.age(),"result":s.result_name(),"busy":s.busy,
        "active_action":(["none","retract","extend"][s.active_action as usize]),"remaining_ms":s.remaining_ms,
        "capabilities":{"stepper":s.capabilities&1!=0,"h_bridge":false,"auxiliary":s.capabilities&4!=0,"extend":false}
    })});
    let blocked_reason = if !is_primary {
        Some("Change drives from the primary GroundStation.")
    } else if !commands {
        Some("Fill-line control permission is required.")
    } else if !idle {
        Some("Drive selection is available in Startup or Idle.")
    } else if inner.storage_error.is_some() {
        Some("Saved drive settings require repair.")
    } else if !valid {
        Some("Waiting for fresh actuator drive readback.")
    } else if proof.is_none_or(|p| {
        observed.is_none_or(|r| p.boot != r.value.generation || p.epoch != r.value.epoch)
    }) {
        Some("Waiting for matching actuator state and output readback.")
    } else if proof.is_some_and(|p| p.outputs & !16 != 0) {
        Some("Switch off actuator outputs before changing drives.")
    } else if inner.settings_busy || observed.is_some_and(|row| row.value.busy) {
        Some("Wait for the drive to stop before changing modes.")
    } else if observed.is_none_or(|row| !matches!(row.value.result, 0 | 6)) {
        Some("Actuator drive settings are unavailable.")
    } else {
        None
    };
    json!({"primary":is_primary,"can_configure":blocked_reason.is_none(),"blocked_reason":blocked_reason,
        "backend_instance":format!("{:016x}",state.plumbing_drive.issuer),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(state)),
        "desired":{"mode":Mode::decode(inner.desired.mode).map(Mode::name),"revision":inner.desired.revision,"durable":inner.durable},
        "board":board,"pending":inner.pending_setting.is_some()||!valid||observed.is_none_or(|row|!row.value.ready()||row.value.mode.map(|m|m as u8)!=Some(inner.desired.mode)),
        "retraction_interlock":retraction,
        "retraction_history_fault":history_fault,
        "motion":motion_view(state,&inner),
        "apply":set_resend::view(&inner),
        "settings_inflight":inner.settings_busy,"message":inner.storage_error.as_ref().unwrap_or(&inner.message)})
}

/// Shared UI/background read-only drive query. Preserve the original nonce
/// and receipt clock; an unanswered request is never re-dated or replaced.
pub(crate) fn request_drive_query(state: &AppState) -> Result<(), String> {
    if !primary(state) {
        return Err("Drive queries require the current primary GS.".into());
    }
    {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        // A drive SET awaiting its reply pauses the query: that reply is the
        // readback (set_resend).
        if inner.settings_busy
            || inner
                .set_track
                .as_ref()
                .is_some_and(|track| track.in_flight())
            || inner.requests.back().is_some_and(|context| {
                context
                    .sent
                    .age()
                    .is_some_and(|age| age < 1_000 || (!context.complete && age <= REQUEST_TTL))
            })
        {
            return Ok(());
        }
    }
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    queue(
        state,
        Request {
            mode: None,
            nonce: rand::random::<u64>().max(1),
            generation: 0,
            epoch: 0,
            issuer: state.plumbing_drive.issuer,
        },
        crate::system_clock::control_packet_stamp(router),
    )
}

/// Nonce-correlated read-only observation, shared by background refresh and
/// explicit readiness checks. A failed/legacy peer never becomes ready.
pub(crate) fn request_motion_query(state: &AppState) -> Result<(), String> {
    if !primary(state) {
        return Err("Motion provenance checks require the primary GS".into());
    }
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let nonce = rand::random::<u64>().max(1);
    let payload =
        motion_wire::query(nonce, state.plumbing_drive.issuer).ok_or("Invalid motion query")?;
    let stamp = crate::system_clock::control_packet_timestamp_ms(router);
    let packet = Packet::new(
        crate::telemetry_schema::data_type(REQUEST_TYPE),
        &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
        &router.sender(),
        stamp,
        Arc::from(payload),
    )
    .map_err(|e| e.to_string())?;
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        // It shares the drive SET's Ordered stream; a drive change happens
        // only with the fill drive idle (set_resend).
        if inner
            .set_track
            .as_ref()
            .is_some_and(|track| track.in_flight())
        {
            return Ok(());
        }
        if inner.motion_queries.back().is_some_and(|q| {
            q.sent.age().is_some_and(|age| {
                age < 1_000
                    || (!q.complete
                        && age <= REQUEST_TTL
                        && q.mode_revision == inner.desired.revision
                        && q.generation == crate::gse::automatic_generation(state))
            })
        }) {
            return Ok(());
        }
        if inner.motion_queries.len() >= 4 {
            inner.motion_queries.pop_front();
        }
        let mode_revision = inner.desired.revision;
        inner.motion_queries.push_back(MotionQuery {
            nonce,
            sent: Moment::now(),
            complete: false,
            generation: crate::gse::automatic_generation(state),
            mode_revision,
        });
    }
    if let Err(error) = router.tx_queue(packet) {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .motion_queries
            .retain(|q| q.nonce != nonce);
        return Err(error.to_string());
    }
    Ok(())
}
/// Margin after the actuator's reported remaining motion time during which
/// a retraction still counts as running (its completion report, sent once,
/// may take one report period plus transit).
const RETRACT_ACTIVE_MARGIN_MS: u64 = 3_000;

/// The actuator reports an accepted retraction still running: its motion
/// status said busy with the retract action, and the remaining time it then
/// reported (the auxiliary drive's timed 25 s move) has not yet run out.
/// The plumbing report says "retracted" only once that move completes, so
/// without this the station would show an accepted, running retraction as
/// unconfirmed and then not triggered. This is display and pending-intent
/// retention only: it never confirms a retraction or admits Launch.
pub(crate) fn retract_motion_active(state: &AppState) -> bool {
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.motion_observed.as_ref().is_some_and(|row| {
        retract_row_active(
            row,
            generation,
            inner.desired.revision,
            row.received.elapsed(),
        )
    })
}
/// A fresh motion status reports the accepted retraction COMPLETED.
pub(crate) fn retract_motion_completed(state: &AppState) -> bool {
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.motion_observed.as_ref().is_some_and(|row| {
        row.generation == generation
            && row.mode_revision == inner.desired.revision
            && row.value.completed_retract()
            && row.received.elapsed().as_millis() <= u128::from(gse_sequence::VALVE_REPORT_FRESH_MS)
    })
}
/// How long a retraction that never reached the actuator shows as failed.
const RETRACT_FAILURE_SHOWN_MS: u128 = 60_000;
/// The auxiliary drive's timed retraction move (the actuator's
/// FILL_DURATION_MS). A retraction the station sent with no actuator motion
/// report is shown running for this long, then unconfirmed.
const RETRACT_MOVE_MS: u32 = wire::TIMED_MOVE_MS;
/// The stepper (main) drive's retraction move: PLUMBING_RETRACT_STEPS
/// (200000 x 100) at PLUMBING_RETRACT_STEP_PERIOD_US (30 us). The actuator
/// reports the plumbing retracted when this move starts, so that report
/// does not end a stepper retraction the station sent within this time.
const STEPPER_RETRACT_MOVE_MS: u32 = 600_000;

/// The QD control's progress: starting (being sent), running (confirmed by
/// the actuator's motion status, or estimated from the station's own send
/// when the actuator has not reported it), completed, failed, or
/// unconfirmed once the estimated move is over without a report. This is
/// presentation only: it never confirms the retraction or admits Launch,
/// which stays with `retraction_gate`.
pub(crate) fn retract_progress(state: &AppState) -> Option<crate::sequences::ControlProgress> {
    use crate::sequences::{ControlProgress, ControlProgressState as S};
    let key = crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8;
    let retracted = state.get_umbilical_valve_state(key) == Some(true);
    let pending = state.get_pending_umbilical_valve_state(key) == Some(true);
    let worker_pending = state.plumbing_drive.motion_journal.pending();
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    let revision = inner.desired.revision;
    let make = |state, confirmed, remaining_ms, message: Option<&str>| {
        Some(ControlProgress {
            state,
            confirmed,
            remaining_ms,
            message: message.map(str::to_owned),
        })
    };
    let row = inner
        .motion_observed
        .as_ref()
        .filter(|row| row.generation == generation && row.mode_revision == revision);
    let sent = inner
        .retract_sent
        .filter(|sent| sent.generation == generation && sent.mode_revision == revision);
    if let Some(row) = row {
        let since = row.received.elapsed();
        if retract_row_active(row, generation, revision, since) {
            let reported = row.value.setting.remaining_ms;
            let remaining = (reported != 0).then(|| {
                reported.saturating_sub(since.as_millis().min(u128::from(u32::MAX)) as u32)
            });
            return make(S::Running, true, remaining, None);
        }
    }
    // Cleared when a new retraction is scheduled, so it is the latest one.
    if let Some(failure) = inner.retract_failure.as_ref()
        && failure.at.elapsed().as_millis() <= RETRACT_FAILURE_SHOWN_MS
    {
        return make(S::Failed, false, None, Some(&failure.message));
    }
    if worker_pending {
        return make(S::Starting, false, None, None);
    }
    // A terminal motion report counts only when it was asked for after the
    // station's latest send, so an earlier operation's result is not shown
    // as this one's.
    let terminal = row.filter(|row| {
        row.received.elapsed().as_millis() <= u128::from(gse_sequence::VALVE_REPORT_FRESH_MS)
            && row.value.accepted_action == 1
            && sent.is_none_or(|sent| row.after.wall > sent.at)
    });
    if let Some(row) = terminal {
        if row.value.completed_retract() {
            return make(S::Completed, true, Some(0), None);
        }
        match row.value.lifecycle {
            3 => {
                return make(
                    S::Failed,
                    true,
                    None,
                    Some("The actuator stopped the retraction before it completed."),
                );
            }
            4 => {
                return make(
                    S::Failed,
                    true,
                    None,
                    Some("The actuator reported a fill-drive fault during the retraction."),
                );
            }
            _ => {}
        }
    }
    let estimate = sent.map(|sent| {
        let elapsed = sent.at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        let stepper = sent.mode == Mode::Stepper as u8;
        (
            sent,
            elapsed,
            if stepper {
                STEPPER_RETRACT_MOVE_MS
            } else {
                RETRACT_MOVE_MS
            },
        )
    });
    // The stepper drive's retracted report comes when its move starts, so it
    // ends only a stepper retraction whose move time has passed.
    let early_report = estimate.is_some_and(|(sent, elapsed, _)| {
        sent.mode == Mode::Stepper as u8 && elapsed < STEPPER_RETRACT_MOVE_MS
    });
    if retracted && !early_report {
        return make(S::Completed, true, Some(0), None);
    }
    if let Some((sent, elapsed, move_ms)) = estimate {
        if elapsed < move_ms {
            let remaining = (sent.mode == Mode::Auxiliary as u8).then(|| RETRACT_MOVE_MS - elapsed);
            return make(
                S::Running,
                false,
                remaining,
                Some("Retraction command sent; running, not confirmed by the actuator."),
            );
        }
        return make(
            S::Unconfirmed,
            false,
            None,
            Some(
                "The retraction move time has passed but the actuator has not confirmed it retracted.",
            ),
        );
    }
    if pending {
        return make(S::Starting, false, None, None);
    }
    None
}
/// Republishes the action policy every second while a QD retraction is
/// starting or running, and once when it leaves that state, so its
/// countdown and end show without waiting for an unrelated policy change.
#[derive(Default)]
pub(crate) struct ProgressPublisher {
    last: Option<Instant>,
    active: bool,
}
impl ProgressPublisher {
    pub(crate) fn poll(&mut self, state: &AppState) -> bool {
        if crate::rrls::is_rrls() {
            return false;
        }
        let active = retract_progress(state).is_some_and(|p| {
            matches!(
                p.state,
                crate::sequences::ControlProgressState::Starting
                    | crate::sequences::ControlProgressState::Running
            )
        });
        let due = self
            .last
            .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(1));
        let publish = (active && due) || (self.active && !active);
        self.active = active;
        if publish {
            self.last = Some(Instant::now());
            state.broadcast_action_policy_snapshot();
        }
        publish
    }
}
fn retract_row_active(
    row: &MotionObservation,
    generation: u64,
    revision: u64,
    since_received: std::time::Duration,
) -> bool {
    let v = row.value;
    row.generation == generation
        && row.mode_revision == revision
        && v.lifecycle == 1
        && v.accepted_action == 1
        && v.setting.busy
        && v.setting.active_action == 1
        && since_received.as_millis()
            <= u128::from(
                u64::from(v.setting.remaining_ms).saturating_add(RETRACT_ACTIVE_MARGIN_MS),
            )
}

pub(crate) fn receive_motion_status(state: &AppState, packet: &Packet) {
    if packet.data_type() != crate::telemetry_schema::data_type(motion_wire::TYPE)
        || state.board_from_network_sender(packet.sender()) != Some(Board::ActuatorBoard)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return;
    }
    let Some(value) = motion_wire::MotionStatus::decode(packet.payload()) else {
        return;
    };
    if value.setting.issuer != state.plumbing_drive.issuer {
        return;
    }
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    let Some(query) = inner
        .motion_queries
        .iter_mut()
        .find(|q| q.nonce == value.setting.nonce)
    else {
        return;
    };
    if query.complete
        || query.generation != crate::gse::automatic_generation(state)
        || query.sent.age().is_none_or(|age| age > REQUEST_TTL)
    {
        return;
    }
    query.complete = true;
    let after = query.sent;
    let generation = query.generation;
    let mode_revision = query.mode_revision;
    if mode_revision != inner.desired.revision
        || inner
            .motion_observed
            .as_ref()
            .is_some_and(|old| old.after.wall >= after.wall)
    {
        return;
    }
    let mut value = value;
    if let Some(old) = inner.motion_observed.as_ref()
        && old.value.original_utc_ms == value.original_utc_ms
        && old.value.origin_epoch == value.origin_epoch
        && old.value.setting.generation == value.setting.generation
        && old.value.accepted_action == value.accepted_action
        && (value.minimum_delay_remaining_ms > old.value.minimum_delay_remaining_ms
            || old.value.lifecycle == 2 && value.lifecycle == 1)
    {
        // A known operation cannot restart its accepted monotonic interval.
        // An inconsistent new proof closes readiness rather than extending a
        // countdown or borrowing the previous successful proof.
        value.lifecycle = 4;
    }
    inner.motion_observed = Some(MotionObservation {
        value,
        after,
        received: Instant::now(),
        generation,
        mode_revision,
    });
    drop(inner);
    state.board_abort.changed.notify_one();
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RetractionGate {
    pub(crate) configured: bool,
    pub(crate) enforced: bool,
    pub(crate) allowed: bool,
    pub(crate) phase: String,
    pub(crate) remaining_ms: Option<u32>,
    pub(crate) message: String,
}
/// RAM-only final admission check. Fresh query ages use local monotonic time;
/// network UTC remains identity only, and disk/SDK work never enters this gate.
pub(crate) fn record_modeled_retraction(
    state: &AppState,
    source: u64,
    ticket: crate::gse::LaunchAdmission,
) -> bool {
    let (generation, manual_epoch, observed_manual_epoch) = ticket.original_ownership();
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.modeled_retraction.is_some_and(|old| {
        old.source == source
            && old.generation == generation
            && old.manual_epoch == manual_epoch
            && old.observed_manual_epoch == observed_manual_epoch
            && old.mode_revision == inner.desired.revision
    }) {
        return false;
    }
    inner.modeled_retraction = Some(ModeledRetraction {
        source,
        started: Instant::now(),
        generation,
        manual_epoch,
        observed_manual_epoch,
        mode_revision: inner.desired.revision,
    });
    true
}
/// Drops a Testing-mode modeled retraction without touching the launch
/// context; a station mode switch calls this so a new Testing session starts
/// without one, as a fresh process did.
pub(crate) fn clear_modeled_retraction_for_mode_switch(state: &AppState) {
    state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .modeled_retraction = None;
}
pub(crate) fn invalidate_modeled_retraction(state: &AppState) {
    state.board_abort.change_launch_context_if(|| {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
            .take()
            .is_some()
    });
}
fn modeled_remaining(started: Instant, now: Instant) -> u32 {
    RETRACT_MOVE_MS.saturating_sub(
        now.saturating_duration_since(started)
            .as_millis()
            .min(u32::MAX as u128) as u32,
    )
}
/// The retraction was requested after the drive selection, ordered as
/// network stamps (epoch, timestamp): one requested after a network clock
/// step back is newer even though its timestamp is lower.
fn retraction_follows_selection(record: &motion_journal::Record, desired: &Desired) -> bool {
    record.original() > desired.source()
}
pub(crate) fn retraction_gate(state: &AppState) -> RetractionGate {
    let (record, error) = state.plumbing_drive.motion_journal.snapshot();
    let pending = state.plumbing_drive.motion_journal.pending();
    let sealed = state.plumbing_drive.motion_journal.sealed();
    let (desired, durable, config_error, settings_busy, pending_setting, motion) = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        (
            inner.desired,
            inner.durable,
            inner.storage_error.clone(),
            inner.settings_busy,
            inner.pending_setting.is_some(),
            inner.motion_observed.as_ref().map(|row| {
                (
                    row.value,
                    row.after.wall,
                    row.received,
                    row.generation,
                    row.mode_revision,
                )
            }),
        )
    };
    let testing = crate::runtime_mode::is_testing();
    let modeled = if testing {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
    } else {
        None
    };
    let modeled_configured = testing && crate::flight_sim::sim_mode_enabled() && modeled.is_some();
    let configured = modeled_configured
        || durable
        || config_error.is_some()
        || record.is_some()
        || error.is_some()
        || state.plumbing_drive.motion_journal.sealed()
        || pending
        || settings_busy
        || pending_setting;
    let hitl = crate::runtime_mode::is_hitl();
    let enforced = if hitl {
        configured && state.hitl_safety_interlock_enabled(0)
    } else {
        configured
    };
    let make = |allowed, phase: &str, remaining_ms, message: &str| RetractionGate {
        configured,
        enforced,
        allowed,
        phase: phase.into(),
        remaining_ms,
        message: message.into(),
    };
    if !configured {
        return make(
            true,
            "not_configured",
            None,
            "Fill plumbing is not configured; its retraction delay is inactive.",
        );
    }
    if config_error.is_some() || error.is_some() {
        return make(
            false,
            "fault",
            None,
            "Plumbing configuration or retraction history needs explicit authorized attention. Launch remains inhibited.",
        );
    }
    if pending || settings_busy || pending_setting {
        return make(
            false,
            "pending",
            None,
            "A plumbing owner or setting is pending. Wait for its actual terminal outcome before Launch.",
        );
    }
    // A busy SDK owner is not a newly observed Stop. Final packet admission
    // still uses the atomic pending-ABORT fence; policy reads must not wait on
    // the SDK or flicker solely because its core is temporarily busy.
    if crate::gse::manual_stop_state(state) == crate::gse::CurrentState::Invalid {
        return make(
            false,
            "needs_check",
            None,
            "A manual Stop is pending. Resolve it before making a new Launch request.",
        );
    }
    if hitl && !enforced {
        // This is the effective server policy, not a claim that old intent or
        // another boot proves retraction. The explicit HITL override removes
        // the retraction requirement; other Launch admission gates still apply.
        return make(
            true,
            "hitl_bypassed",
            None,
            "HITL retraction enforcement is disabled. Retraction completion is not asserted; other Launch interlocks still apply.",
        );
    }
    if sealed && record.is_none() {
        return make(
            false,
            "needs_check",
            None,
            "Retraction history is CLOSED. A fresh durable retraction intent and actual checks are required; optional delay settings do not bypass uncertainty.",
        );
    }
    if testing && crate::flight_sim::sim_mode_enabled() {
        let Some(model) = modeled else {
            return make(
                false,
                "needs_check",
                None,
                "Explicitly trigger modeled retraction before the Testing minimum-delay check.",
            );
        };
        if model.mode_revision != desired.revision
            || model.generation != crate::gse::automatic_generation(state)
            || model.manual_epoch != state.manual_abort_intent.epoch()
            || model.observed_manual_epoch != state.deferred_abort.manual_epoch()
        {
            return make(
                false,
                "needs_check",
                None,
                "The modeled retraction belongs to an older Stop/reset or drive context. An explicit new model intent is required.",
            );
        }
        let remaining = modeled_remaining(model.started, Instant::now());
        return if remaining == 0 {
            make(
                true,
                "ready",
                Some(0),
                "Testing model: 25 monotonic seconds elapsed after accepted modeled retraction; no hardware or physical-disconnection proof is claimed.",
            )
        } else {
            make(
                false,
                "countdown",
                Some(remaining),
                "Testing model: Launch waits 25 monotonic seconds from the explicitly accepted modeled retraction.",
            )
        };
    }
    let Some(record) = record else {
        return make(
            false,
            "needs_check",
            None,
            "Retract the configured fill plumbing, then check actual completion before Launch.",
        );
    };
    if !record.valid()
        || record.mode != desired.mode
        || record.mode_revision != desired.revision
        || !retraction_follows_selection(&record, &desired)
        || record.generation != crate::gse::automatic_generation(state)
        || record.manual_epoch != state.manual_abort_intent.epoch()
        || record.observed_manual_epoch != state.deferred_abort.manual_epoch()
        || crate::gse::manual_stop_pending(state)
    {
        return make(
            false,
            "needs_check",
            None,
            "The retained retraction belongs to an older drive or Stop/reset context. Make a fresh explicit retraction after resolving interlocks.",
        );
    }
    let Some((proof, after, received, generation, revision)) = motion else {
        return make(
            false,
            "needs_check",
            None,
            "Check actual retraction status; retained intent alone does not prove motion or elapsed time.",
        );
    };
    if generation != record.generation
        || revision != record.mode_revision
        || !proof.setting.ready()
        || proof.setting.mode.map(|mode| mode as u8) != Some(record.mode)
        || proof.setting.generation != record.boot
        || proof.setting.epoch != record.epoch
        || proof.origin_epoch != record.epoch
        || proof.original_utc_ms != record.original_utc_ms
        || proof.accepted_action != 1
        || !matches!(proof.lifecycle, 1 | 2)
    {
        return make(
            false,
            "needs_check",
            None,
            "Fresh same-operation retraction proof is required. Check readiness, then make a separate Launch request.",
        );
    }
    if after.elapsed().as_millis() > crate::sim_freshness::wall_ms(FRESH_MS) as u128 {
        let remaining = (proof.minimum_delay_remaining_ms != 0).then(|| {
            proof
                .minimum_delay_remaining_ms
                .saturating_sub(received.elapsed().as_millis().min(u32::MAX as u128) as u32)
        });
        return make(
            false,
            if remaining.is_some() {
                "countdown"
            } else {
                "needs_check"
            },
            remaining,
            "Retraction timing is an estimate until fresh same-operation completion is checked. Launch remains locked.",
        );
    }
    if proof.minimum_delay_remaining_ms != 0 {
        let remaining = proof
            .minimum_delay_remaining_ms
            .saturating_sub(received.elapsed().as_millis().min(u32::MAX as u128) as u32);
        return make(
            false,
            "countdown",
            Some(remaining),
            "Launch is locked until at least 25 seconds after the actuator actually accepted retraction. Check fresh completion when the countdown ends.",
        );
    }
    if !record.matches_motion(proof) {
        return make(
            false,
            "needs_check",
            Some(0),
            "The minimum interval alone is insufficient: actual retraction must complete without busy, Stop or fault.",
        );
    }
    let Some(safe) = crate::board_recovery::actuator_cached_motion_safe_proof(state) else {
        return make(
            false,
            "needs_check",
            Some(0),
            "Fresh actual actuator safe-state readback is required before Launch.",
        );
    };
    if safe.boot != record.boot
        || safe.epoch != record.epoch
        || match record.mode {
            0 => safe.outputs & !16 != 0,
            2 => safe.outputs != 0,
            _ => true,
        }
    {
        return make(
            false,
            "needs_check",
            Some(0),
            "Actuator identity or commanded outputs do not match completed retraction readiness.",
        );
    }
    make(
        true,
        "ready",
        Some(0),
        "The actual retraction minimum interval and completion checks passed; other Launch interlocks still apply. This is not physical-disconnection proof: check by eye that the QD has disconnected.",
    )
}
fn motion_view(state: &AppState, inner: &Inner) -> Value {
    let Some(row) = inner.motion_observed.as_ref() else {
        return json!({"known":false,"ready":false,"message":"Check actual accepted retraction provenance; legacy status is insufficient."});
    };
    let current = row.generation == crate::gse::automatic_generation(state)
        && row.mode_revision == inner.desired.revision
        && row.after.age().is_some_and(|age| age <= FRESH_MS);
    let (intent, journal_error) = state.plumbing_drive.motion_journal.snapshot();
    let identity_matches = intent
        .as_ref()
        .is_some_and(|intent| intent.matches_motion(row.value));
    json!({"known":true,"fresh":current,"ready":false,
        "durable_identity_matches":identity_matches,"journal_error":journal_error,
        "worker_pending":state.plumbing_drive.motion_journal.pending(),
        "completed_minimum_delay_proof":current&&row.value.completed_retract(),
        "boot":format!("{:016x}",row.value.setting.generation),"epoch":row.value.setting.epoch,
        "origin_epoch":row.value.origin_epoch,"source_utc_ms":row.value.original_utc_ms,
        "accepted_action":row.value.accepted_action,"lifecycle":row.value.lifecycle,
        "busy":row.value.setting.busy,"minimum_delay_remaining_ms":row.value.minimum_delay_remaining_ms,
        "message":"Actuator proof is not durable host intent or mechanical position proof."})
}
pub(crate) fn receive_status(state: &AppState, packet: &Packet) {
    if packet.data_type() != crate::telemetry_schema::data_type(STATUS_TYPE)
        || state.board_from_network_sender(packet.sender()) != Some(Board::ActuatorBoard)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return;
    }
    let Some(value) = Status::decode(packet.payload()) else {
        return;
    };
    if value.issuer != state.plumbing_drive.issuer {
        return;
    }
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    let Some(context) = inner
        .requests
        .iter_mut()
        .find(|c| c.request.nonce == value.nonce)
    else {
        return;
    };
    if context.complete
        || context.recovery_generation != crate::gse::automatic_generation(state)
        || context.sent.age().is_none_or(|age| age > REQUEST_TTL)
    {
        return;
    }
    if value.result == 1 {
        return;
    } // Pending is not a completed, fresh proof.
    let after = context.sent;
    let recovery_generation = context.recovery_generation;
    let desired_revision = context.desired_revision;
    context.complete = true;
    let setting = context.request.mode;
    let expected = (context.request.generation, context.request.epoch);
    if setting.is_some()
        && value.result == 0
        && (setting != value.mode || expected != (value.generation, value.epoch))
    {
        return;
    }
    if setting.is_some() && set_resend::superseded_send(&inner, &value) {
        return;
    }
    let refusal = (value.result != 0)
        .then(|| crate::ab_command_gate::recent_drive_refusal(state, Instant::now()))
        .flatten();
    let tracked = inner.set_track.as_ref().is_some_and(|track| track.active());
    if !tracked {
        if setting.is_some() && inner.pending_setting == Some(value.nonce) {
            inner.pending_setting = None;
        }
        // A fresh QUERY challenge can reconcile a lost SET reply or a GS restart.
        // Matching persisted board value is still distinct from delivery ACK.
        if setting.is_none()
            && desired_revision == inner.desired.revision
            && value.ready()
            && value.mode.map(|mode| mode as u8) == Some(inner.desired.mode)
        {
            inner.pending_setting = None;
        }
    }
    inner.message = if value.result == 0 {
        "Actual actuator readback received; physical position is not verified.".into()
    } else if let Some(reason) = refusal.as_ref() {
        format!(
            "Actuator drive operation returned {}: refused by AB because {reason}.",
            value.result_name()
        )
    } else {
        format!("Actuator drive operation returned {}.", value.result_name())
    };
    inner.observed = Some(Observation {
        value,
        after,
        recovery_generation,
    });
    // A tracked drive change is confirmed only by readback of its own
    // request identity; until then the panel keeps showing its progress.
    let notice = if tracked {
        let notice = set_resend::on_reply(&mut inner, setting.is_some(), &value, refusal);
        if let Some(track) = inner.set_track.as_ref().filter(|track| track.active()) {
            inner.message = set_resend::applying_message(track);
        }
        notice
    } else {
        None
    };
    drop(inner);
    set_resend::raise(state, notice);
}

/// The AB reported why it refused a drive change (ab_command_gate); the
/// drive panel shows it as the latest result.
pub(crate) fn note_board_refusal(state: &AppState, message: String) {
    state.plumbing_drive.inner.lock().unwrap().message = message;
}
#[cfg(test)]
pub(crate) fn view_for_test(state: &AppState) -> Value {
    view(state, true)
}

#[derive(Clone)]
struct PreparedRequest {
    request: Request,
    packet: Packet,
    sent: Moment,
}
fn prepare_request(
    state: &AppState,
    request: Request,
    stamp: crate::network_stamp::Stamp,
) -> Result<PreparedRequest, String> {
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let bytes = request.encode().ok_or("Invalid drive request identity")?;
    let packet = Packet::new(
        crate::telemetry_schema::data_type(REQUEST_TYPE),
        &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
        &router.sender(),
        stamp.ms.max(0) as u64,
        Arc::from(bytes),
    )
    .map_err(|_| "Cannot prepare drive request")?
    .with_time_epoch(stamp.epoch);
    Ok(PreparedRequest {
        request,
        packet,
        sent: Moment::now(),
    })
}
fn queue(
    state: &AppState,
    request: Request,
    stamp: crate::network_stamp::Stamp,
) -> Result<(), String> {
    let prepared = prepare_request(state, request, stamp)?;
    queue_prepared_request(state, prepared, false)
}
fn queue_prepared_request(
    state: &AppState,
    prepared: PreparedRequest,
    nonwaiting: bool,
) -> Result<(), String> {
    queue_prepared(state, prepared, nonwaiting, false)
}
/// `check`: a tracked drive change's own check query, outside the
/// background query budget.
fn queue_prepared(
    state: &AppState,
    prepared: PreparedRequest,
    nonwaiting: bool,
    check: bool,
) -> Result<(), String> {
    let PreparedRequest {
        request,
        packet,
        sent,
    } = prepared;
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let previous_pending;
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        // Serialize the shared UI/background read-only budget with insertion.
        // SET admission is unchanged; only an answered query permits the next
        // one-second refresh before its original five-second timeout.
        if request.mode.is_none()
            && !check
            && (inner.settings_busy
                || inner
                    .set_track
                    .as_ref()
                    .is_some_and(|track| track.in_flight())
                || inner.requests.back().is_some_and(|context| {
                    context
                        .sent
                        .age()
                        .is_some_and(|age| age < 1_000 || (!context.complete && age <= REQUEST_TTL))
                }))
        {
            return Ok(());
        }
        if inner
            .requests
            .iter()
            .any(|context| context.request.nonce == request.nonce)
        {
            return Err("Repeated request nonce".into());
        }
        if inner.requests.len() == 4 {
            inner.requests.pop_front();
        }
        let desired_revision = inner.desired.revision;
        inner.requests.push_back(Context {
            request,
            sent,
            complete: false,
            recovery_generation: crate::gse::automatic_generation(state),
            desired_revision,
        });
        previous_pending = inner.pending_setting;
        if request.mode.is_some() {
            inner.pending_setting = Some(request.nonce);
        }
    }
    // SDK ingress can take inner; never call into the router while holding it.
    #[cfg(test)]
    if nonwaiting {
        http_tests::before_drive_set_offer(state);
    }
    let source_ms = packet.timestamp();
    let admission = if nonwaiting {
        router.try_tx_queue(packet)
    } else {
        router.tx_queue(packet)
    };
    if admission.is_ok() && request.mode.is_some() {
        // The actuator saves this request time as its selection's identity.
        crate::board_config_sync::note_ab_drive_source(source_ms);
    }
    if let Err(error) = admission {
        {
            let mut inner = state.plumbing_drive.inner.lock().unwrap();
            inner.requests.retain(|c| c.request.nonce != request.nonce);
            // A SET that never left is not pending.
            if inner.pending_setting == Some(request.nonce) {
                inner.pending_setting = previous_pending;
            }
        }
        if crate::core_busy::is_core_busy(&error) {
            return Err(DRIVE_CORE_BUSY.into());
        }
        // Desired remains pending; only a new correlated query can reconcile it.
        return Err(format!("Drive request was not admitted: {error}"));
    }
    Ok(())
}
/// A drive SET the SDK refused only because its core was held: not admitted.
const DRIVE_CORE_BUSY: &str = "Drive request was not admitted: router core busy";

pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/actuator/plumbing/status", get(status))
        .route("/api/actuator/plumbing/query", post(query))
        .route("/api/actuator/plumbing/settings", post(settings))
        .route(
            "/api/actuator/plumbing/retraction-history/inspect",
            post(inspect_history_fault),
        )
        .route(
            "/api/actuator/plumbing/retraction-history/reset",
            post(reset_history_fault),
        )
}
async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    Json(view(
        &state,
        principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
    ))
    .into_response()
}
async fn query(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Drive queries require the current primary GS.",
        );
    }
    if let Err(message) = request_drive_query(&state) {
        return error(StatusCode::SERVICE_UNAVAILABLE, message);
    }
    Json(view(
        &state,
        principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
    ))
    .into_response()
}

#[derive(Deserialize)]
struct SettingsRequest {
    mode: String,
    expected_generation: String,
    expected_epoch: u32,
    backend_instance: String,
    expected_revision: u64,
    expected_reset_epoch: String,
    #[serde(default)]
    release_stepper: bool,
}
async fn settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SettingsRequest>,
) -> Response {
    let generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let admission = crate::gse::plumbing_admission_ticket(&state);
    let origin = state
        .topology_router
        .get()
        .and_then(|router| crate::system_clock::required_control_network_stamp(router).ok());
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !principal.permissions.send_commands || !principal.allows_command_name("RetractPlumbing") {
        return error(
            StatusCode::FORBIDDEN,
            "Fill-line command permission required.",
        );
    }
    let Some(origin) = origin else {
        return error(
            StatusCode::CONFLICT,
            "Network UTC is required before changing drives.",
        );
    };
    let worker = state.clone();
    match tokio::task::spawn_blocking(move || {
        apply_settings(&worker, body, generation, origin, admission)
    })
    .await
    {
        Ok(Ok(changed)) => (
            if changed {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            Json(view(&state, true)),
        )
            .into_response(),
        Ok(Err((status, message))) => error(status, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Drive settings worker failed; query actual state before retrying.",
        ),
    }
}

fn apply_settings(
    state: &AppState,
    body: SettingsRequest,
    generation: u64,
    origin: crate::network_stamp::Stamp,
    admission: crate::gse::LaunchAdmission,
) -> Result<bool, (StatusCode, String)> {
    let fail = |message: &str| (StatusCode::CONFLICT, message.to_string());
    let mode = Mode::from_name(&body.mode).ok_or_else(|| fail("Invalid drive selection."))?;
    let expected = u64::from_str_radix(&body.expected_generation, 16)
        .map_err(|_| fail("Invalid board generation."))?;
    let _settings = state.plumbing_drive.settings_gate.lock().unwrap();
    if body.expected_reset_epoch != format!("{generation:016x}") {
        return Err(fail("Recovery context changed; query again."));
    }
    let _owner = crate::gse::claim_plumbing_settings_dispatch(state, generation)
        .ok_or_else(|| fail("Drive change cancelled by recovery."))?;
    let _busy = SettingsBusy(&state.plumbing_drive);
    crate::gse::with_plumbing_admission(state, admission, || ()).map_err(fail)?;
    if !primary(state) || !configuration_state(state) {
        return Err(fail("Drive changes require primary GS in Startup or Idle."));
    }
    let router = state
        .topology_router
        .get()
        .ok_or_else(|| fail("Network UTC is unavailable."))?;
    if !crate::network_stamp::is_fresh_on(router, origin, 5_000, 1_000) {
        return Err(fail(
            "Drive request expired during authorization; submit a new request.",
        ));
    }
    if body.backend_instance != format!("{:016x}", state.plumbing_drive.issuer) {
        return Err(fail("Backend changed; query again."));
    }
    let board_proof = crate::board_recovery::actuator_configuration_proof(state)
        .ok_or_else(|| fail("Fresh actuator Startup/Idle and output readback is required."))?;
    let desired = {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.storage_error.is_some() {
            return Err(fail(
                "Saved configuration requires repair before changing drives.",
            ));
        }
        if inner.desired.revision != body.expected_revision {
            return Err(fail("Saved drive changed; query again."));
        }
        // The same change asked again while it is being applied: the
        // tracked one is re-sent as needed under the same revision.
        if let Some(message) = set_resend::already_applying(&inner, mode) {
            inner.message = message;
            return Ok(false);
        }
        let observed = inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .ok_or_else(|| fail("Fresh actuator query is required."))?;
        let current = observed.value;
        if !matches!(current.result, 0 | 6)
            || current.busy
            || current.generation != expected
            || current.epoch != body.expected_epoch
        {
            return Err(fail("Actuator changed or is moving; query again."));
        }
        if board_proof.boot != current.generation || board_proof.epoch != current.epoch {
            return Err(fail(
                "Actuator board and drive readbacks disagree; query both again.",
            ));
        }
        if current.mode == Some(Mode::HBridge) || (current.mode.is_none() && current.result != 6) {
            return Err(fail(
                "Drive metadata is unsupported; query actual state before changing drives.",
            ));
        }
        if body.release_stepper && current.mode == Some(Mode::Auxiliary) {
            return Err(fail(
                "Holding torque release is only valid when explicitly switching from legacy or unknown metadata to auxiliary.",
            ));
        }
        if mode == Mode::Auxiliary
            && current.ready()
            && current.mode == Some(mode)
            && inner.desired.mode == mode as u8
            && inner.pending_setting.is_none()
            && board_proof.outputs == 0
            && !body.release_stepper
        {
            inner.message =
                "Auxiliary drive is already confirmed; no new setting was saved.".into();
            return Ok(false);
        }
        if mode == Mode::Stepper
            && inner.pending_setting.is_none()
            && current.ready()
            && current.mode == Some(Mode::Stepper)
            && board_proof.outputs & !16 == 0
        {
            if inner.desired.mode == 0 && !body.release_stepper {
                inner.message="Legacy stepper is already selected and holding torque is unchanged; no new setting was saved.".into();
                return Ok(false);
            }
            return Err(fail(
                "Stepper holding torque is active; no changed desired setting was saved.",
            ));
        }
        let release = mode == Mode::Auxiliary
            && current.mode != Some(Mode::Auxiliary)
            && body.release_stepper;
        if board_proof.outputs & !16 != 0 || (board_proof.outputs & 16 != 0 && !release) {
            return Err(fail(
                "All actuator outputs must be off; only explicit legacy-to-aux release may release idle stepper holding torque.",
            ));
        }
        if body.release_stepper && mode != Mode::Auxiliary {
            return Err(fail(
                "Holding torque release is only valid for an explicit switch to auxiliary.",
            ));
        }
        if !mode.supported(current.capabilities) {
            return Err(fail(
                "Selected drive is unavailable on this board revision.",
            ));
        }
        if current.mode != Some(Mode::Auxiliary) && mode == Mode::Auxiliary && !body.release_stepper
        {
            return Err(fail(
                "Explicit release of idle stepper holding torque is required.",
            ));
        }
        if origin <= inner.desired.source() || origin <= inner.last_motion() {
            return Err(fail("Drive request predates the saved selection."));
        }
        Desired {
            version: 1,
            mode: mode as u8,
            revision: inner
                .desired
                .revision
                .checked_add(1)
                .ok_or_else(|| fail("Drive revision exhausted."))?,
            source_ms: origin.ms as u64,
            source_epoch: origin.epoch,
        }
    };
    let nonce = rand::random::<u64>().max(1);
    let saved = desired.save(&state.plumbing_drive.path, nonce);
    // The reload may also perform IO; keep it outside every SDK-ingress lock.
    let reloaded = if saved.is_err() {
        Desired::load(&state.plumbing_drive.path).ok().flatten()
    } else {
        None
    };
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if let Err(message) = saved {
            // Rename may have succeeded before a directory flush failed. Keep
            // the visible value honest, inhibit apply, and never queue SET.
            if let Some(actual) = reloaded {
                inner.desired = actual;
            }
            inner.durable = false;
            inner.storage_error = Some(message.clone());
            return Err((StatusCode::INSUFFICIENT_STORAGE, message));
        }
        inner.desired = desired;
        inner.durable = true;
        inner.pending_setting = Some(nonce);
        inner.message = "Desired drive saved; actual actuator confirmation is pending.".into();
        if inner.observed.as_ref().is_none_or(|row| {
            !fresh(state, row)
                || row.value.busy
                || row.value.generation != expected
                || row.value.epoch != body.expected_epoch
        }) {
            return Err(fail(
                "Desired drive saved, but actuator changed; no SET was queued. Query again.",
            ));
        }
    }
    let final_proof = crate::board_recovery::actuator_configuration_proof(state);
    if !configuration_state(state)
        || final_proof.is_none_or(|p| {
            p.boot != expected
                || p.epoch != body.expected_epoch
                || p.outputs & !16 != 0
                || (p.outputs & 16 != 0 && !(mode == Mode::Auxiliary && body.release_stepper))
        })
    {
        return Err(fail(
            "Desired drive saved, but actuator configuration proof changed; no SET was queued. Query again.",
        ));
    }
    if !crate::network_stamp::is_fresh_on(router, origin, REQUEST_TTL, 1_000) {
        return Err(fail(
            "Desired drive saved, but its original request expired before admission. Query and explicitly retry.",
        ));
    }
    let request = Request {
        mode: Some(mode),
        nonce,
        generation: expected,
        epoch: body.expected_epoch,
        issuer: state.plumbing_drive.issuer,
    };
    let prepared = prepare_request(state, request, origin)
        .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))?;
    let retired = set_resend::retired_count(state);
    // A held SDK core admitted nothing: the same prepared SET (same nonce
    // and timestamp) is offered again, briefly, with admission re-run.
    crate::core_busy::retry_blocking(
        || {
            crate::gse::with_plumbing_admission(state, admission, || {
                queue_prepared_request(state, prepared.clone(), true).map(|()| {
                    // A fresh selected-mode intent must not inherit the old mode's
                    // software dedup. Keep accepted history and all unrelated entries.
                    state
                        .last_command_ms
                        .lock()
                        .unwrap()
                        .remove("dedup:RetractPlumbing");
                })
            })
            .map_err(fail)?
            .map(|()| true)
            .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))
        },
        |error| error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == DRIVE_CORE_BUSY,
    )
    .inspect(|_| {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        let notice = set_resend::begin(
            state,
            &mut inner,
            set_resend::SetOrigin::Operator,
            &request,
            body.release_stepper,
            origin.ms.max(0) as u64,
            retired,
            Instant::now(),
        );
        drop(inner);
        set_resend::raise(state, notice);
    })
}

/// Legacy firmware retains its existing behavior until an explicit selection.
/// A selected auxiliary/bridge drive needs fresh matching actual readback.
pub(crate) fn motion_ready(state: &AppState) -> Result<(), String> {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    motion_ready_inner(state, &inner)
}
fn motion_ready_inner(state: &AppState, inner: &Inner) -> Result<(), String> {
    if inner.settings_busy || inner.pending_setting.is_some() || inner.storage_error.is_some() {
        return Err("Drive configuration is not ready.".into());
    }
    if inner.desired.mode == 0
        && inner.desired.revision == 0
        && !inner.durable
        && inner.observed.is_none()
    {
        return Ok(());
    }
    let observed = inner
        .observed
        .as_ref()
        .filter(|row| fresh(state, row))
        .ok_or("Fresh actuator drive readback is required.")?;
    if !observed.value.ready() {
        return Err(format!(
            "Actuator drive is not ready ({}). Check drive settings.",
            observed.value.result_name()
        ));
    }
    if observed.value.busy {
        let action = ["idle", "retracting", "extending"][observed.value.active_action as usize];
        return Err(format!(
            "Actuator is {action} ({} ms remaining). Wait for it to stop.",
            observed.value.remaining_ms
        ));
    }
    if observed.value.mode.map(|mode| mode as u8) != Some(inner.desired.mode) {
        let label = |mode| match mode {
            Some(Mode::Stepper) => "Stepper",
            Some(Mode::Auxiliary) => "Auxiliary",
            Some(Mode::HBridge) => "H-bridge",
            None => "unknown drive",
        };
        return Err(format!(
            "Actuator drive config is out of sync: the actuator reports {}; the station selected {}. \
            The station re-applies its saved drive automatically in Startup or Idle; a drive the station never saved is shown \
            as a conflict under Board config sync.",
            label(observed.value.mode),
            label(Mode::decode(inner.desired.mode))
        ));
    }
    Ok(())
}

/// What the board config resync needs from the drive readback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DriveSync {
    /// The station saved a selection (otherwise there is nothing to resync).
    pub(crate) managed: bool,
    pub(crate) desired_mode: u8,
    /// Request time of the station's latest write of the saved selection.
    pub(crate) desired_source_ms: u64,
    /// A station drive change is in flight (settings worker or unconfirmed SET).
    pub(crate) pending: bool,
    /// Fresh actuator readback: (result, mode, setting identity, boot, busy).
    pub(crate) board: Option<(u8, Option<Mode>, u16, u64, bool)>,
}
pub(crate) fn drive_sync(state: &AppState) -> DriveSync {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    DriveSync {
        managed: inner.desired.revision != 0 || inner.durable,
        desired_mode: inner.desired.mode,
        desired_source_ms: inner.desired.source_ms,
        pending: inner.settings_busy || inner.pending_setting.is_some(),
        board: inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .map(|row| {
                let v = row.value;
                (v.result, v.mode, v.setting_id, v.generation, v.busy)
            }),
    }
}
pub(crate) fn mode_label(mode: u8) -> &'static str {
    match Mode::decode(mode) {
        Some(Mode::Stepper) => "stepper",
        Some(Mode::HBridge) => "H-bridge",
        Some(Mode::Auxiliary) => "auxiliary",
        None => "unknown",
    }
}

/// Why the station cannot re-apply its saved drive now, or None. The same
/// conditions as an operator drive change, except that switching a
/// stepper-default actuator back to the saved auxiliary drive releases the
/// idle stepper's holding torque (the operator approved that release when
/// saving auxiliary; a wiped or defaulted actuator energizes it at boot).
pub(crate) fn resync_block_reason(state: &AppState) -> Option<String> {
    change_block_reason(state, None, false, false)
}

/// The drive-change gates for a resync (`mode` None: the saved drive) or a
/// re-send of a tracked change (`own`: its own pending SET does not block
/// it; `release`: the operator approved releasing the stepper's holding
/// torque for it).
fn change_block_reason(
    state: &AppState,
    mode: Option<Mode>,
    release: bool,
    own: bool,
) -> Option<String> {
    if let Some(reason) = change_state_block(state) {
        return Some(reason);
    }
    let proof = crate::board_recovery::actuator_configuration_proof(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.settings_busy || (!own && inner.pending_setting.is_some()) {
        return Some("A drive change is already in progress.".into());
    }
    let Some(row) = inner.observed.as_ref().filter(|row| fresh(state, row)) else {
        return Some("Waiting for fresh actuator drive readback.".into());
    };
    let current = row.value;
    if current.busy {
        return Some("Deferred: the fill drive is moving.".into());
    }
    let Some(proof) = proof else {
        return Some("Waiting for fresh actuator Startup/Idle and output readback.".into());
    };
    if proof.boot != current.generation || proof.epoch != current.epoch {
        return Some("Waiting for matching actuator state and drive readback.".into());
    }
    let Some(mode) = mode.or_else(|| Mode::decode(inner.desired.mode)) else {
        return Some("Saved drive selection is unsupported.".into());
    };
    if !mode.supported(current.capabilities) {
        return Some("The saved drive is unavailable on this actuator.".into());
    }
    let release = mode == Mode::Auxiliary
        && current.mode != Some(Mode::Auxiliary)
        && (release || current.mode == Some(Mode::Stepper));
    if proof.outputs & !16 != 0 || (proof.outputs & 16 != 0 && !release) {
        return Some("Deferred: actuator outputs are on.".into());
    }
    None
}
/// The station-side drive-change gates that need no actuator readback.
fn change_state_block(state: &AppState) -> Option<String> {
    if crate::rrls::is_rrls() || !primary(state) {
        return Some("Only the primary GroundStation re-applies drive settings.".into());
    }
    if !configuration_state(state) {
        return Some(format!(
            "Deferred: drive settings change only in Startup or Idle (station is in {:?}).",
            state.local_flight_state_snapshot()
        ));
    }
    if state.plumbing_drive.motion_journal.pending() || retract_motion_active(state) {
        return Some("Deferred: a retraction is in progress.".into());
    }
    if crate::gse::manual_stop_pending(state) {
        return Some("Deferred: a manual Stop is pending.".into());
    }
    if state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .storage_error
        .is_some()
    {
        return Some("Saved drive settings require repair.".into());
    }
    None
}

/// Re-applies the station's saved drive to an actuator that lost it (reflash,
/// wiped or defaulted storage) or holds an older station write. Keeps the
/// saved revision; records this request time as the selection's source, as
/// the actuator does. The change is then followed (set_resend) until the
/// actuator's readback confirms it.
pub(crate) fn resync_drive(state: &AppState) -> Result<(), String> {
    set_resend::send_set(state, set_resend::SendKind::Resync, Instant::now())
}

/// Operator conflict resolution "keep the actuator's drive": the station
/// saves the actuator's current selection as its own, without a SET.
pub(crate) fn adopt_board_drive(state: &AppState) -> Result<&'static str, String> {
    if !primary(state) {
        return Err("Change drives from the primary GroundStation.".into());
    }
    let _settings = state.plumbing_drive.settings_gate.lock().unwrap();
    let next = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.settings_busy || inner.pending_setting.is_some() || inner.storage_error.is_some() {
            return Err("A drive change is in progress or saved settings need repair.".into());
        }
        let row = inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .ok_or("Waiting for fresh actuator drive readback.")?;
        let mode = row
            .value
            .mode
            .filter(|m| row.value.ready() && *m != Mode::HBridge)
            .ok_or("The actuator reports no usable drive selection to keep.")?;
        Desired {
            version: 1,
            mode: mode as u8,
            revision: inner
                .desired
                .revision
                .checked_add(1)
                .ok_or("Drive revision exhausted.")?,
            source_ms: inner.desired.source_ms,
            source_epoch: inner.desired.source_epoch,
        }
    };
    next.save(&state.plumbing_drive.path, rand::random::<u64>().max(1))?;
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    inner.desired = next;
    inner.durable = true;
    inner.message = "Kept the actuator's drive as the station's saved selection.".into();
    Ok(mode_label(next.mode))
}
#[cfg(test)]
pub(crate) fn set_desired_for_test(state: &AppState, mode: u8, revision: u64, source_ms: u64) {
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    inner.desired = Desired {
        version: 1,
        mode,
        revision,
        source_ms,
        source_epoch: 0,
    };
    inner.durable = true;
}

pub(crate) fn completion_timeout_ms(state: &AppState) -> u64 {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.observed.is_some() {
        // The drive's move plus 5 s for its completion report.
        if inner.desired.mode == 0 {
            u64::from(STEPPER_RETRACT_MOVE_MS) + 5_000
        } else {
            u64::from(RETRACT_MOVE_MS) + 5_000
        }
    } else {
        5_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(state: &AppState, nonce: u64, mode: u8, result: u8) -> [u8; 40] {
        let mut bytes = [0; 40];
        bytes[0] = 1;
        bytes[1] = result;
        bytes[2] = mode;
        bytes[3] = 5;
        bytes[4..12].copy_from_slice(&nonce.to_le_bytes());
        bytes[12..20].copy_from_slice(&7u64.to_le_bytes());
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&state.plumbing_drive.issuer.to_le_bytes());
        bytes
    }
    fn context(state: &AppState, nonce: u64, mode: Option<Mode>) {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .requests
            .push_back(Context {
                request: Request {
                    mode,
                    nonce,
                    generation: 7,
                    epoch: 3,
                    issuer: state.plumbing_drive.issuer,
                },
                sent: Moment::now(),
                complete: false,
                recovery_generation: crate::gse::automatic_generation(state),
                desired_revision: 0,
            });
    }
    fn deliver(state: &AppState, sender: &str, bytes: &[u8]) {
        let packet = Packet::new(
            crate::telemetry_schema::data_type(STATUS_TYPE),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            1,
            Arc::from(bytes),
        )
        .unwrap();
        receive_status(state, &packet);
    }
    #[tokio::test]
    async fn wrong_sender_nonce_or_payload_never_confirms_a_selection() {
        let state = crate::state::tests::test_app_state().await;
        context(&state, 9, None);
        deliver(&state, "VB", &frame(&state, 9, 0, 0));
        deliver(&state, "AB", &frame(&state, 8, 0, 0));
        assert!(
            Packet::new(
                crate::telemetry_schema::data_type(STATUS_TYPE),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "AB",
                1,
                Arc::from(&frame(&state, 9, 0, 0)[..39])
            )
            .is_err()
        );
        assert!(
            state
                .plumbing_drive
                .inner
                .lock()
                .unwrap()
                .observed
                .is_none()
        );
        deliver(&state, "AB", &frame(&state, 9, 0, 0));
        let value = view(&state, true);
        assert_eq!(value["board"]["mode"], "stepper");
        assert_eq!(value["board"]["fresh"], true);
        assert_eq!(value["board"]["capabilities"]["h_bridge"], false);
    }
    #[tokio::test]
    async fn duplicate_reply_cannot_slide_freshness_or_replace_actual_state() {
        let state = crate::state::tests::test_app_state().await;
        context(&state, 9, None);
        deliver(&state, "AB", &frame(&state, 9, 0, 0));
        {
            let mut inner = state.plumbing_drive.inner.lock().unwrap();
            let observed = inner.observed.as_mut().unwrap();
            observed.after.wall -= std::time::Duration::from_millis(6_000);
            if let Some(model) = observed.after.model.as_mut() {
                *model = model.checked_sub(6_000).unwrap_or(u64::MAX);
            }
        }
        deliver(&state, "AB", &frame(&state, 9, 2, 0));
        let value = view(&state, true);
        assert_eq!(value["board"]["fresh"], false);
        assert_eq!(value["board"]["mode"], "stepper");
        assert!(motion_ready(&state).is_err());
    }
    #[tokio::test]
    async fn pending_or_superseded_setting_cannot_enable_motion_and_fresh_query_can_reconcile() {
        let state = crate::state::tests::test_app_state().await;
        {
            let mut inner = state.plumbing_drive.inner.lock().unwrap();
            inner.desired.mode = 2;
            inner.pending_setting = Some(9);
        }
        context(&state, 9, Some(Mode::Auxiliary));
        deliver(&state, "AB", &frame(&state, 9, 2, 1));
        assert_eq!(view(&state, true)["pending"], true);
        assert!(motion_ready(&state).is_err());
        let mut wrong_epoch = frame(&state, 9, 2, 0);
        wrong_epoch[20..24].copy_from_slice(&4u32.to_le_bytes());
        deliver(&state, "AB", &wrong_epoch);
        assert!(motion_ready(&state).is_err());
        context(&state, 10, None);
        deliver(&state, "AB", &frame(&state, 10, 2, 0));
        assert_eq!(view(&state, true)["pending"], false);
        assert!(motion_ready(&state).is_ok());
        assert_eq!(completion_timeout_ms(&state), 30_000);
    }
    #[tokio::test]
    async fn io_metadata_allows_explicit_retry_context_but_never_motion_or_automatic_repair() {
        let state = crate::state::tests::test_app_state().await;
        context(&state, 9, None);
        deliver(&state, "AB", &frame(&state, 9, 255, 6));
        let value = view(&state, true);
        assert_eq!(value["board"]["fresh"], true);
        assert_eq!(value["board"]["ready"], false);
        assert!(motion_ready(&state).is_err());
        assert!(!state.plumbing_drive.path.exists());
    }
    #[tokio::test]
    async fn stale_recovery_generation_refuses_before_any_settings_file_mutation() {
        let state = crate::state::tests::test_app_state().await;
        let generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
        let body = SettingsRequest {
            mode: "auxiliary".into(),
            expected_generation: "0000000000000007".into(),
            expected_epoch: 3,
            backend_instance: format!("{:016x}", state.plumbing_drive.issuer),
            expected_revision: 0,
            expected_reset_epoch: format!("{:016x}", generation + 1),
            release_stepper: true,
        };
        let error = apply_settings(
            &state,
            body,
            generation + 1,
            crate::network_stamp::Stamp::new(0, 1000),
            crate::gse::plumbing_admission_ticket(&state),
        )
        .unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert!(!state.plumbing_drive.path.exists());
        assert_eq!(
            state
                .operator_dispatch_inflight
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }
    /// After a 4 h network clock step back, a retraction requested after the
    /// drive selection still follows it (no needs_check); one stamped before
    /// the selection does not. Journals and selections written before
    /// SEDSnet 6 read as epoch 0.
    #[test]
    fn retraction_after_a_backward_step_follows_the_selection() {
        let selected = 1_800_000_000_000u64;
        let desired = Desired {
            version: 1,
            mode: 2,
            revision: 4,
            source_ms: selected,
            source_epoch: 3,
        };
        let record = |epoch: u16, ms: u64| motion_journal::Record {
            version: 1,
            original_utc_ms: ms,
            original_epoch: epoch,
            mode: 2,
            mode_revision: 4,
            boot: 7,
            epoch: 2,
            generation: 1,
            manual_epoch: 0,
            observed_manual_epoch: 0,
        };
        let after_step = record(4, selected - 4 * 3_600_000 + 60_000);
        assert!(retraction_follows_selection(&after_step, &desired));
        assert!(!retraction_follows_selection(
            &record(3, selected - 1),
            &desired
        ));
        let legacy: motion_journal::Record = serde_json::from_value(serde_json::json!({
            "version": 1, "original_utc_ms": 5, "mode": 2, "mode_revision": 4, "boot": 7,
            "epoch": 2, "generation": 1, "manual_epoch": 0, "observed_manual_epoch": 0
        }))
        .unwrap();
        assert_eq!(legacy.original_epoch, 0);
        let legacy: Desired = serde_json::from_value(
            serde_json::json!({"version":1,"mode":2,"revision":4,"source_ms":5}),
        )
        .unwrap();
        assert_eq!(legacy.source_epoch, 0);
    }
    #[test]
    fn desired_selection_round_trips_and_invalid_storage_never_becomes_a_default_write() {
        let path = std::env::temp_dir().join(format!(
            "gs-plumbing-file-test-{:016x}/settings.json",
            rand::random::<u64>()
        ));
        assert!(Desired::load(&path).unwrap().is_none());
        let value = Desired {
            version: 1,
            mode: 2,
            revision: 8,
            source_ms: 123456,
            source_epoch: 0,
        };
        value.save(&path, 3).unwrap();
        let loaded = Desired::load(&path).unwrap().unwrap();
        assert_eq!(
            (loaded.mode, loaded.revision, loaded.source_ms),
            (2, 8, 123456)
        );
        fs::write(&path, b"not a config").unwrap();
        assert!(Desired::load(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"not a config");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

async fn inspect_history_fault(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Inspect retraction history at the primary GS.",
        );
    }
    let worker = state.clone();
    match tokio::task::spawn_blocking(move || worker.plumbing_drive.motion_journal.inspect_fault())
        .await
    {
        Ok(Ok(())) => Json(view(
            &state,
            principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
        ))
        .into_response(),
        Ok(Err(message)) => error(StatusCode::CONFLICT, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Retraction history inspection failed; original evidence remains unchanged.",
        ),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryReset {
    backend_instance: String,
    reset_epoch: String,
    fault_fingerprint: String,
    fault_revision: u64,
    confirmation: String,
}
async fn reset_history_fault(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<HistoryReset>,
) -> Response {
    let generation = crate::gse::capture_operator_origin(&state);
    let ticket = crate::gse::plumbing_admission_ticket(&state);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !principal.permissions.send_commands || !principal.allows_command_name("RetractPlumbing") {
        return error(
            StatusCode::FORBIDDEN,
            "Fill-line command permission is required to reset retraction history.",
        );
    }
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Retraction history reset requires the primary GS.",
        );
    }
    if generation.is_none()
        || body.reset_epoch != format!("{:016x}", generation.unwrap())
        || body.backend_instance != format!("{:016x}", state.plumbing_drive.issuer)
        || body.confirmation != "RESET RETRACTION JOURNAL"
        || body.fault_fingerprint.len() != 64
        || !body
            .fault_fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return error(
            StatusCode::CONFLICT,
            "Retraction history confirmation changed; inspect and confirm again.",
        );
    }
    let fault = state.plumbing_drive.motion_journal.fault_context();
    if !fault.resettable
        || fault.revision != body.fault_revision
        || fault.fingerprint.as_deref() != Some(&body.fault_fingerprint)
    {
        return error(
            StatusCode::CONFLICT,
            "Retraction fault context changed or original evidence is unreadable; inspect and confirm again.",
        );
    }
    let generation = generation.unwrap();
    if !crate::gse::reserve_plumbing_worker(&state, ticket, || {
        state
            .plumbing_drive
            .motion_journal
            .reserve_repair(body.fault_revision, &body.fault_fingerprint)
    }) {
        return error(
            StatusCode::CONFLICT,
            "Original admission changed or retraction history has an owner. No reset was admitted.",
        );
    }
    let worker = state.clone();
    let reservation = MotionWorkerReservation(worker.clone());
    match tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _reservation = reservation;
        let _claim = crate::gse::claim_operator_dispatch(&worker, generation).ok_or((
            StatusCode::CONFLICT,
            "Recovery closed admission before history reset".into(),
        ))?;
        crate::gse::with_plumbing_admission(&worker, ticket, || ())
            .map_err(|e| (StatusCode::CONFLICT, e.into()))?;
        worker
            .plumbing_drive
            .motion_journal
            .repair_closed(body.fault_revision, &body.fault_fingerprint)
            .map_err(|e| (StatusCode::INSUFFICIENT_STORAGE, e))?;
        crate::gse::with_plumbing_admission(&worker, ticket, || {
            worker.plumbing_drive.motion_journal.publish_closed()
        })
        .map_err(|e| {
            (
                StatusCode::CONFLICT,
                format!("{e}; durable history remains CLOSED, no motion was sent"),
            )
        })?;
        Ok(())
    })
    .await
    {
        Ok(Ok(())) => (StatusCode::OK, Json(view(&state, true))).into_response(),
        Ok(Err((status, message))) => error(status, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Retraction history reset worker failed; Launch remains inhibited.",
        ),
    }
}
