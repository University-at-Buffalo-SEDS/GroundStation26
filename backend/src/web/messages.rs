//! WebSocket and REST message types.

use super::*;

/// Outgoing WebSocket messages to the frontend.
/// This is what the frontend will deserialize:
///   { "ty": "telemetry_batch", "data": [ ...TelemetryRow... ] }
///   { "ty": "warning",   "data": { ...WarningMsg... } }
///   { "ty": "error",     "data": { ...ErrorMsg... } }
#[derive(Serialize)]
#[serde(tag = "ty", content = "data")]
pub enum WsOutMsg {
    TelemetryBatch(Vec<TelemetryRow>),
    Warning(WarningMsg),
    FlightState(FlightStateWire),
    MissionPhase(crate::mission_phase::MissionPhaseMsg),
    FlightMaxima(crate::flight_maxima::FlightMaxima),
    /// The FC's Kalman filter status (`fc_estimator`).
    FcEstimator(crate::fc_estimator::Status),
    /// The FC's integrated ground test status (`igt`).
    IgtStatus(crate::igt::Status),
    /// The personnel proximity lock (`proximity_lock`): states and names,
    /// never positions.
    ProximityLock(crate::proximity_lock::Status),
    LaunchClock(LaunchClockMsg),
    Error(ErrorMsg),
    AlertAckState(AlertAckStateMsg),
    AlertConditions(crate::alert_conditions::Snapshot),
    DisconnectionNotesChanged,
    /// A shared alert occurrence review was recorded: reread `GET /api/alerts/reviews`.
    AlertReviewsChanged,
    /// Re-read the authorized session for this connection.
    SessionChanged,
    BoardAbort(crate::board_abort::Snapshot),
    BoardStatus(BoardStatusMsg),
    NetworkTopology(NetworkTopologyMsg),
    Notifications(Vec<PersistentNotification>),
    Notification(PersistentNotification),
    Messages(Vec<PersistentNotification>),
    ActionPolicy(ActionPolicyMsg),
    FillTargets(FillTargetsConfig),
    RecordingStatus(RecordingStatusMsg),
    NetworkTime(NetworkTimeMsg),
    DashboardReset,
    CalibrationChanged,
    /// The backend switched mode in process:
    /// `{"mode","label","policy_epoch","layout_revision"}`. A fresh
    /// `ActionPolicy` follows; the UI refetches the layout.
    StationModeChanged(serde_json::Value),
}
#[derive(Clone, Serialize)]
pub struct FlightStateMsg {
    pub state: FlightState,
}
/// The WebSocket `FlightState` message under the state-split contract:
/// `state` is the network-level value (set (a)), the GS-only fill sub-phase
/// and the FC's detailed phase ride beside it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FlightStateWire {
    pub state: crate::types::NetworkFlightState,
    pub label: &'static str,
    pub fill_phase: Option<FlightState>,
    pub fill_phase_label: Option<&'static str>,
    pub fc_phase: Option<crate::fc_phase::FcPhaseDto>,
    /// Integrated ground test: FC flight states come from a replayed flight
    /// (FC ground test Sim, or Done after a replay). Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub simulated: bool,
}
impl FlightStateWire {
    pub fn new(local: FlightState, state: &AppState) -> Self {
        // An RRLS shows the primary's state while its broadcast is current.
        let local = crate::station_state::presented_flight_state(local);
        let network = local.network();
        let fill_phase = crate::mission_phase::fill_phase(local);
        Self {
            state: network,
            label: network.label(),
            fill_phase,
            fill_phase_label: fill_phase.map(crate::mission_phase::detailed_label),
            fc_phase: state
                .fc_phase
                .dto(crate::telemetry_task::get_current_timestamp_ms()),
            simulated: crate::mission_phase::flight_simulated(state),
        }
    }
}
#[derive(Clone, Serialize)]
pub struct ValveStateMsg {
    pub timestamp_ms: i64,
    pub pilot_open: Option<bool>,
    pub normally_open_open: Option<bool>,
    pub dump_open: Option<bool>,
    pub igniter_on: Option<bool>,
    pub nitrogen_open: Option<bool>,
    pub nitrous_open: Option<bool>,
    pub retract_plumbing: Option<bool>,
}
/// Warning row sent to frontend (and stored in AppState channel)
#[derive(Clone, Serialize)]
pub struct WarningMsg {
    pub timestamp_ms: i64,
    pub message: String,
    #[serde(flatten)]
    pub condition: Option<crate::alert_conditions::ConditionLink>,
}
/// Error row sent to frontend (and stored in AppState channel)
#[derive(Clone, Serialize)]
pub struct ErrorMsg {
    pub timestamp_ms: i64,
    pub message: String,
    #[serde(flatten)]
    pub condition: Option<crate::alert_conditions::ConditionLink>,
}
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub struct AlertAckStateMsg {
    pub warning_ack_timestamp_ms: i64,
    pub error_ack_timestamp_ms: i64,
    /// Operator-cleared history: events at or before this time are not shown.
    #[serde(default)]
    pub history_cleared_through_ms: i64,
}
/// DTO returned by /api/alerts
/// Frontend expects:
///   [{ "timestamp_ms": i64, "severity": "warning"|"error", "message": "..." }, ...]
#[derive(Clone, Serialize)]
pub struct AlertDto {
    pub timestamp_ms: i64,
    pub severity: String,
    pub message: String,
    #[serde(flatten)]
    pub condition: Option<crate::alert_conditions::ConditionLink>,
}
#[derive(Serialize)]
pub struct GpsPoint {
    pub lat: f64,
    pub lon: f64,
}
#[derive(Serialize)]
pub struct GpsResponse {
    pub rocket: Option<GpsPoint>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct NetworkTimeMsg {
    pub timestamp_ms: i64,
}
