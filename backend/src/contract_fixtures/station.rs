//! Station modes, vehicle geometry, action policy, alerts and radio modem fixtures.

use super::*;

/// Station mode V2: capability snapshot, review challenge, confirmation
/// receipt, the snapshot after the in-process switch, and the websocket
/// `StationModeChanged` frame.
pub(super) async fn station_modes(root: &Path, state: &Arc<AppState>, out: &mut Fixtures) {
    let dir = root.join("station-mode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("instance-id"), "contractfixture0001").unwrap();
    let config = Config {
        rrls: false,
        supervised: true,
        flight_sim: false,
        dir,
        simulation: false,
        flight_model: false,
        firmware: false,
        firmware_unavailable: None,
        restart_delay: Duration::ZERO,
        switch_delay: Duration::ZERO,
        station_resets: false,
        stand_in_links: || 0,
        hardware_connected: |_| None,
    };
    let switch = Arc::new(Switch::new(config, Arc::new(RestartSignal::default())));
    let app = crate::station_mode_switch::routes_with(Some(switch)).with_state(state.clone());
    let before = get_ok(&app, "/api/station-modes", Some("operator")).await;
    let binding = json!({
        "backend_instance": before["backend_instance"],
        "principal_context": before["principal_context"],
        "authority_id": before["authority_id"],
        "revision": before["revision"],
        "policy_epoch": before["policy_epoch"],
        "current_id": before["current"]["id"],
        "target_id": "hitl",
    });
    let (status, challenge) = call(
        app.clone(),
        "POST",
        "/api/station-modes/prepare",
        Some("operator"),
        Some(binding),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    // A Simulation change restarts instead of switching in place.
    let restart_binding = json!({
        "backend_instance": before["backend_instance"],
        "principal_context": before["principal_context"],
        "authority_id": before["authority_id"],
        "revision": before["revision"],
        "policy_epoch": before["policy_epoch"],
        "current_id": before["current"]["id"],
        "target_id": "testing-simulation",
    });
    let (status, restart_challenge) = call(
        app.clone(),
        "POST",
        "/api/station-modes/prepare",
        Some("operator"),
        Some(restart_binding),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restart_challenge}");
    // The restart review replaced the in-place one; review again to confirm.
    let (status, challenge2) = call(
        app.clone(),
        "POST",
        "/api/station-modes/prepare",
        Some("operator"),
        Some(json!({
            "backend_instance": before["backend_instance"],
            "principal_context": before["principal_context"],
            "authority_id": before["authority_id"],
            "revision": before["revision"],
            "policy_epoch": before["policy_epoch"],
            "current_id": before["current"]["id"],
            "target_id": "hitl",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{challenge2}");
    let mut confirmation = challenge2.clone();
    let object = confirmation.as_object_mut().unwrap();
    for key in [
        "current",
        "target",
        "summary",
        "required_confirmation",
        "expires_in_ms",
    ] {
        object.remove(key);
    }
    // Nothing is typed: Confirm sends the ticket and binding only.
    assert!(
        challenge2["required_confirmation"].is_null(),
        "{challenge2}"
    );
    let (status, accepted) = call(
        app.clone(),
        "POST",
        "/api/station-modes/confirm",
        Some("operator"),
        Some(confirmation),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let mut after = Value::Null;
    for _ in 0..200 {
        after = get_ok(&app, "/api/station-modes", Some("operator")).await;
        if after["transition"]["state"] != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(after["transition"]["state"], "applied", "{after}");
    let change = crate::station_mode_switch::last_change().expect("switch announced");
    let frame = serde_json::to_value(WsOutMsg::StationModeChanged(change)).unwrap();

    // Random per process or per review; keep links between files intact.
    let boot = |epoch: &Value| {
        epoch
            .as_str()
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_owned()
    };
    let pairs = vec![
        (boot(&before["policy_epoch"]), "boot-fixture"),
        (
            challenge["ticket"].as_str().unwrap().to_owned(),
            "fixture-ticket-1",
        ),
        (
            challenge["transition_id"].as_str().unwrap().to_owned(),
            "switch-fixture-1",
        ),
        (
            restart_challenge["ticket"].as_str().unwrap().to_owned(),
            "fixture-ticket-2",
        ),
        (
            restart_challenge["transition_id"]
                .as_str()
                .unwrap()
                .to_owned(),
            "switch-fixture-2",
        ),
        (
            challenge2["ticket"].as_str().unwrap().to_owned(),
            "fixture-ticket-3",
        ),
        (
            challenge2["transition_id"].as_str().unwrap().to_owned(),
            "switch-fixture-3",
        ),
    ];
    for (name, mut value) in [
        ("station-modes/snapshot", before),
        ("station-modes/prepare-in-process", challenge),
        ("station-modes/prepare-restart", restart_challenge),
        ("station-modes/confirm-accepted", accepted),
        ("station-modes/snapshot-after-switch", after),
        ("websocket/station-mode-changed", frame),
    ] {
        replace_text(&mut value, &pairs);
        // Process-wide counter bumped by every in-process switch.
        pin_fields(&mut value, &["layout_revision"]);
        out.add(name, value);
    }
}
/// `GET /api/definitions/version`: content hashes of the layout and diagrams
/// the dashboard polls to notice a station-side change (docs/live-diagrams.md).
/// The hashes follow every layout edit, so they are pinned to their format.
pub(super) async fn definitions_version(app: &axum::Router, out: &mut Fixtures) {
    let mut value = get_ok(app, crate::definitions::PATH, Some("viewer")).await;
    for key in ["layout", "diagrams"] {
        let version = value[key].as_str().unwrap_or_default();
        assert!(
            version.len() == 16 && version.bytes().all(|b| b.is_ascii_hexdigit()),
            "{value}"
        );
    }
    pin_fields(&mut value, &["layout", "diagrams"]);
    out.add("definitions/version", value);
}
/// `GET /api/vehicle/geometry`: the built-in design's drawn geometry (docs/vehicle-geometry.md).
pub(super) async fn vehicle_geometry(app: &axum::Router, out: &mut Fixtures) {
    out.add(
        "vehicle/geometry",
        get_ok(app, crate::vehicle_geometry::PATH, Some("viewer")).await,
    );
}
/// `GET /api/layout`'s `live_summary`: the readings the phone's lock-screen
/// live status shows (labels, units, channels), chosen by the station.
pub(super) async fn live_summary(app: &axum::Router, out: &mut Fixtures) {
    let layout = get_ok(app, "/api/layout", Some("viewer")).await;
    let items = layout["live_summary"].clone();
    assert!(
        items.as_array().is_some_and(|items| !items.is_empty()),
        "{layout}"
    );
    out.add("layout/live-summary", items);
}
/// `GET /api/station_mode` (operating mode metadata).
pub(super) async fn operating_mode(app: &axum::Router, out: &mut Fixtures) {
    out.add(
        "station-mode/status",
        get_ok(app, "/api/station_mode", Some("viewer")).await,
    );
}
/// `GET /api/board-recovery/status` for a viewer and an operator.
pub(super) async fn board_recovery(app: &axum::Router, out: &mut Fixtures) {
    for user in ["viewer", "operator"] {
        let mut value = get_ok(app, "/api/board-recovery/status", Some(user)).await;
        pin_fields(
            &mut value,
            &[
                "generated_at_ms",
                "server_time_ms",
                "now_ms",
                "age_ms",
                "expires_at_ms",
                "instance",
                "backend_instance",
                "context",
            ],
        );
        out.add(&format!("board-recovery/status-{user}"), value);
    }
}
/// The state-split flight state: `GET /flightstate` and the websocket
/// `FlightState` frame in a fill sub-phase (network Fill plus `fill_phase`)
/// and in flight (network InFlight plus the FC's detailed `fc_phase`).
pub(super) async fn flight_state(app: &axum::Router, state: &Arc<AppState>, out: &mut Fixtures) {
    let before = state.local_flight_state_snapshot();
    *state.state.lock().unwrap() = crate::types::FlightState::NitrousFill;
    out.add(
        "flight-state/get-fill",
        get_ok(app, "/flightstate", Some("viewer")).await,
    );
    *state.state.lock().unwrap() = crate::types::FlightState::InFlight;
    crate::fc_phase::observe(
        state,
        crate::types::FlightState::Descent as u8,
        crate::fc_phase::Source::FcStateReport,
        0,
    );
    let mut frame = serde_json::to_value(WsOutMsg::FlightState(crate::web::FlightStateWire::new(
        state.local_flight_state_snapshot(),
        state,
    )))
    .unwrap();
    frame["data"]["fc_phase"]["age_ms"] = json!(0);
    out.add("websocket/flight-state-in-flight", frame);
    *state.state.lock().unwrap() = before;
}
/// `GET /api/launch_clock` on an idle station: no anchor, and the countdown
/// length the next Launch runs (the UI header's idle `T- 00:10`).
pub(super) async fn launch_clock(app: &axum::Router, state: &Arc<AppState>, out: &mut Fixtures) {
    let before = std::mem::replace(
        &mut *state.launch_clock.lock().unwrap(),
        crate::telemetry_db::LaunchClockMsg::idle(),
    );
    out.add(
        "launch-clock/get-idle",
        get_ok(app, "/api/launch_clock", Some("viewer")).await,
    );
    *state.launch_clock.lock().unwrap() = before;
}
/// `GET /api/action_policy` and the websocket `ActionPolicy` frame, with a
/// network-variable output that has a `network_note`.
pub(super) async fn action_policy(app: &axum::Router, state: &Arc<AppState>, out: &mut Fixtures) {
    // Network-variable outputs read process-wide state that other tests
    // change; the fixture shows them as the station does before the network
    // has carried any value (the case that sets `network_note`).
    let view = crate::network_variables::NetworkOutputView {
        requested: true,
        confirmed: None,
        readback_seen: false,
    };
    let note = crate::sequences::network_output_note(view);
    assert!(note.is_some());
    let mut policy = get_ok(app, "/api/action_policy", Some("viewer")).await;
    let mut network_outputs = 0;
    for control in policy["controls"].as_array_mut().unwrap() {
        if crate::sequences::network_output_view(control["cmd"].as_str().unwrap()).is_some() {
            control["requested"] = json!(view.requested);
            control["actuated"] = json!(view.confirmed);
            control["network_note"] = json!(note);
            network_outputs += 1;
        }
    }
    assert!(
        network_outputs > 0,
        "the policy lists network-variable outputs: {policy}"
    );
    out.add("action-policy/get", policy);
    let mut snapshot = state.action_policy_snapshot();
    snapshot
        .controls
        .retain(|control| crate::sequences::network_output_view(&control.cmd).is_none());
    // A QD retraction the station sent and the actuator has not yet reported.
    if let Some(qd) = snapshot
        .controls
        .iter_mut()
        .find(|control| control.cmd == "RetractPlumbing")
    {
        qd.progress = Some(crate::sequences::ControlProgress {
            state: crate::sequences::ControlProgressState::Running,
            confirmed: false,
            remaining_ms: Some(31_000),
            message: Some(
                "Retraction command sent; running, not confirmed by the actuator.".into(),
            ),
        });
    }
    snapshot.controls.push(crate::sequences::ActionControl {
        attempt_message: None,
        confirm: None,
        disabled_reason: None,
        cmd: "ToggleAvBayUnderglow".into(),
        enabled: true,
        blink: crate::sequences::BlinkMode::None,
        actuated: view.confirmed,
        requested: Some(view.requested),
        network_note: note,
        progress: None,
    });
    out.add(
        "websocket/action-policy",
        serde_json::to_value(WsOutMsg::ActionPolicy(snapshot)).unwrap(),
    );
}
/// Alerts: `GET /api/alerts`, `POST /api/alerts/ack`, the websocket
/// `AlertAckState` frame and `POST /api/alerts/history/clear`.
pub(super) async fn alerts(app: &axum::Router, state: &Arc<AppState>, out: &mut Fixtures) {
    crate::alert_condition_runtime::restore_empty_for_test(state);
    state.clear_alert_history_through(T0);
    for (offset, severity) in [(1_000, "warning"), (2_000, "error")] {
        state.cache_recent_alert(AlertDto {
            timestamp_ms: T0 + offset,
            severity: severity.into(),
            message: format!("Contract fixture {severity}"),
            condition: None,
        });
    }
    // Cleared events are never returned.
    state.cache_recent_alert(AlertDto {
        timestamp_ms: T0 - 1_000,
        severity: "error".into(),
        message: "Cleared before the fixture".into(),
        condition: None,
    });
    out.add(
        "alerts/list",
        get_ok(app, "/api/alerts?minutes=20", Some("viewer")).await,
    );
    let (status, ack) = call(
        app.clone(),
        "POST",
        "/api/alerts/ack",
        Some("operator"),
        Some(json!({"warning_timestamp_ms": T0 + 1_000, "error_timestamp_ms": T0 + 2_000})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ack}");
    out.add("alerts/ack", ack);
    out.add(
        "websocket/alert-ack-state",
        serde_json::to_value(WsOutMsg::AlertAckState(state.alert_ack_state_snapshot())).unwrap(),
    );
    let (status, mut cleared) = call(
        app.clone(),
        "POST",
        "/api/alerts/history/clear",
        Some("operator"),
        Some(json!({"confirm": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    pin_fields(
        &mut cleared,
        &[
            "cleared_at_ms",
            "cleared_through_ms",
            "at_ms",
            "timestamp_ms",
        ],
    );
    out.add("alerts/history-clear", cleared);
}
/// `/api/network_diagnostics` `radio_tx_budget`: the radio writer budget's own
/// diagnostics, as the route embeds them.
/// The bounds of the condition snapshot (`GET /api/alert_conditions`, the
/// `AlertConditions` frame): at most `max_keys` entries in `evaluated` and in
/// `awaiting_evidence`, at most `max_records` records. Clients refuse a larger
/// snapshot, so their limits are tested against this fixture.
pub(super) fn alert_condition_limits(out: &mut Fixtures) {
    use crate::alert_conditions::{HISTORY_PER_SEVERITY, MAX_KEYS};
    out.add(
        "alerts/condition-limits",
        json!({
            "max_keys": MAX_KEYS,
            "history_per_severity": HISTORY_PER_SEVERITY,
            "max_records": HISTORY_PER_SEVERITY * 2 + MAX_KEYS,
        }),
    );
}
pub(super) fn radio_tx_budget(out: &mut Fixtures) {
    let budget = crate::telemetry_task::TxQueueBudget::new(4096);
    let mut diagnostics = budget.diagnostics();
    // Ordered-exhaustion counts are process-wide, and other tests drive real
    // exhaustions through the router worker's queue service; the fixture
    // shows a station that has seen none.
    diagnostics["ordered_exhausted_by_type"] = json!({});
    diagnostics["unordered_exhausted_by_type"] = json!({});
    diagnostics["silent_owners_retired"] = json!({
        "retired_ordered": 0, "retired_unordered": 0,
        "completed_ordered": 0, "completed_unordered": 0,
    });
    out.add("network-diagnostics/radio-tx-budget", diagnostics);
}
/// `view_profiles` of a saved-data replay's context
/// (`GET /api/recordings/{id}/replay/context`): what each replay view shows.
pub(super) fn replay_view_profiles(out: &mut Fixtures) {
    out.add(
        "replay-context/view-profiles",
        serde_json::to_value(crate::recording_replay::context::view_profiles()).unwrap(),
    );
}
/// `link_health` of `GET /api/network_topology` and the websocket
/// `NetworkTopology` frame: the fill system, AV bay and RRLS links the live
/// diagrams bind to (`{"status": "link:<id>"}`). The route reads process-wide
/// board ages and the recovery radio, so the fixture is the same projection
/// over fixed inputs: a fill system with a silent DAQ, an AV bay reached
/// through the RRLS, and an RRLS relaying both ways.
pub(super) fn link_health(out: &mut Fixtures) {
    use crate::link_health::{Rrls, project, tests};
    use crate::types::Board;
    let boards = tests::boards(&[
        (Board::GatewayBoard, Some(200)),
        (Board::ValveBoard, Some(350)),
        (Board::ActuatorBoard, Some(420)),
        (Board::DaqBoard, Some(31_000)),
        (Board::FlightComputer, Some(4_500)),
        (Board::RFBoard, Some(900)),
        (Board::PowerBoard, None),
    ]);
    let rrls = Rrls::Primary(crate::rrls::TopologyObservation {
        relaying: true,
        command_ready: true,
        relay_requested: true,
        direct_age_ms: Some(9_000),
        relay_change: Some("12 s ago: no direct AV-bay frame for 3.0 s".into()),
        ..tests::observation()
    });
    out.add(
        "network-topology/link-health",
        json!({"link_health": project(&boards, &rrls)}),
    );
}
/// `GET /api/radio/modem`. The route reports process-wide modem state that
/// other tests change, so the fixture is the same `Status` type filled with a
/// completed check (a real `Report` and an RF board block decoded from
/// BOARD_HEALTH words); the route's own reply must have the same fields.
pub(super) async fn radio_modem(app: &axum::Router, out: &mut Fixtures) {
    use crate::comms::rfd_modem::{self, Mode, Outcome, Policy, RegisterRow, Report, Trigger};
    let mut report = Report::skipped(
        Trigger::Startup,
        Mode::Fix,
        "Radio modem settings match the profile",
    );
    report.outcome = Outcome::Matched;
    report.identity = Some("RFD900x".into());
    report.registers = vec![
        RegisterRow {
            number: 5,
            name: Some("GLOBAL_RETRIES".into()),
            observed: Some(10),
            expected: Some(10),
            policy: Policy::Fix,
            status: "match",
        },
        RegisterRow {
            number: 3,
            name: Some("NETID".into()),
            observed: Some(25),
            expected: None,
            policy: Policy::Info,
            status: "info",
        },
    ];
    report.warnings = vec!["Contract fixture warning".into()];
    report.finished_unix_ms = 1;
    // RF board BOARD_HEALTH: matched check, ATI5 names, fix mode.
    let mut words = vec![0u32; 24];
    (words[0], words[1], words[2], words[4]) = (1, 1 | 8, 9, 1000);
    words[13] = 1 | (1 << 4) | (2 << 10) | (0x04 << 16) | (10 << 24);
    words[15] = 3968 | (50 << 16);
    words[22] = 32768 | (64 << 16) | (10 << 24);
    let rf_board = rfd_modem::decode_rf_status(&words);
    assert!(rf_board.is_some());
    let status = rfd_modem::Status {
        available: true,
        profile_name: Some("deployed".into()),
        opt_in_profile: false,
        rolled_out_all_nodes: true,
        configured_mode: Mode::Fix,
        running: false,
        reconfiguration_allowed: true,
        blocked_reason: None,
        needs_attention: report.needs_attention(),
        report: Some(report),
        rf_board,
        receive_quality: crate::comms::link_quality::Snapshot {
            good_frames_last_minute: 120,
            crc_failures_last_minute: 2,
            good_frames_total: 5000,
            crc_failures_total: 7,
        },
    };
    let value = serde_json::to_value(status).unwrap();
    let live = get_ok(app, "/api/radio/modem", Some("viewer")).await;
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&live), keys(&value), "the route serves this type");
    out.add("radio/modem", value);
}
/// `GET /api/radio/link_stats`. Process-wide like the modem route, so the
/// fixture is the `Status` type filled with two operator reads of a SiK-format
/// `ATI7` report and their derived intervals; the route must serve the same
/// fields.
pub(super) async fn radio_link_stats(app: &axum::Router, out: &mut Fixtures) {
    use crate::comms::radio_link_stats::{
        self as stats, HostInterval, HostTotals, ModemSample, ReadOutcome, ReadTrigger,
    };
    let report = |line: &str| stats::parse_ati7(&[line.to_string()]).unwrap();
    let first = report(
        "L/R RSSI: 182/176  L/R noise: 41/39 pkts: 37  txe=0 rxe=4 stx=0 srx=0 ecc=0/0 temp=38 dco=0",
    );
    let second = report(
        "L/R RSSI: 176/0  L/R noise: 43/0 pkts: 412  txe=0 rxe=9 stx=0 srx=0 ecc=0/0 temp=39 dco=0",
    );
    let then = HostTotals {
        good_frames: 5_000,
        crc_failures: 7,
        radio_rx_packets: Some(9_000),
        radio_tx_packets: Some(3_000),
        radio_tx_retries: Some(40),
    };
    let now = HostTotals {
        good_frames: 5_430,
        crc_failures: 10,
        radio_rx_packets: Some(9_600),
        radio_tx_packets: Some(3_200),
        radio_tx_retries: Some(46),
    };
    let modem = stats::modem_delta(&first, &second, 60_000);
    let host = stats::host_delta(&then, &now, 60_000);
    let sample = ModemSample {
        unix_ms: 1_700_000_060_000,
        trigger: ReadTrigger::Operator,
        outcome: ReadOutcome::Read,
        summary: "modem link statistics read".into(),
        identity: Some("RFD ASYNC 4.03 on RFD900X2".into()),
        signal: Some(stats::signal(&second)),
        counters: Some(second),
        modem_interval: Some(modem),
        host_interval: Some(host),
        damaged_vs_lost: Some(stats::damaged_vs_lost(&modem, Some(&host))),
        raw: vec!["L/R RSSI: 176/0  L/R noise: 43/0 pkts: 412  txe=0 rxe=9 stx=0 srx=0 ecc=0/0 temp=39 dco=0".into()],
        radio_hold_ms: 2_950,
        data_mode: "resumed",
        host_totals: None,
    };
    let interval = HostInterval {
        end_unix_ms: 1_700_000_060_000,
        delta: stats::host_delta(&then, &now, 10_000),
        modem_hold: true,
    };
    let status = stats::Status {
        available: true,
        read_allowed: true,
        blocked_reason: None,
        running: false,
        poll_period_s: None,
        host_period_ms: stats::HOST_PERIOD_MS,
        last_read: Some(sample.clone()),
        reads: vec![sample],
        host_recent: vec![interval],
        host_last_5_min: stats::sum_host(&[interval]),
        mesh: crate::comms::slot_grid::MeshStatus {
            slots_enabled: true,
            grid_locked: true,
            rrls_absent: false,
            rrls_heard_age_ms: Some(350),
            rf_beacon_delivery: Some(0.97),
            rf_link_etx: Some(1.03),
            airtime_cost_100b_us: Some(15_450),
            off_grid_frames: 0,
            size_refusals: 0,
            link_estimate_bytes_per_s: Some(crate::comms::slot_grid::link_estimate(false, 1.03).0),
            link_estimate_latency_us: Some(crate::comms::slot_grid::link_estimate(false, 1.03).1),
            fec: Some(crate::comms::radio_fec::FecStatus {
                enabled: true,
                active_repairs: 0,
                loss_permille: Some(4),
                protected_frames: 1_840,
                repairs_emitted: 31,
                repairs_written: 29,
                repair_bytes_written: 2_610,
                repairs_skipped: 2,
                repair_bytes_skipped: 180,
                repairs_received: 27,
                recovered_frames: 3,
                unrecoverable_blocks: 0,
            }),
            ..crate::comms::slot_grid::mesh_status()
        },
    };
    let value = serde_json::to_value(status).unwrap();
    let live = get_ok(app, "/api/radio/link_stats", Some("viewer")).await;
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&live), keys(&value), "the route serves this type");
    out.add("radio/link-stats", value);
}
/// The proximity lock: on with a pad and someone in range (what is blocked
/// and allowed, served by the station), one device ignored, and no pad
/// (a warning only).
pub(super) async fn proximity(app: &axum::Router, out: &mut Fixtures) {
    crate::proximity_lock::TEST_PAD.with(|cell| {
        cell.set(Some(crate::proximity_lock::Pad {
            lat_deg: 31.0,
            lon_deg: -102.0,
        }))
    });
    let (code, _) = call(
        app.clone(),
        "PUT",
        "/api/proximity/settings",
        Some("administrator"),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let report = |device: &str, name: &str, in_range: bool| {
        json!({"v": 1, "device_id": device, "device_name": name, "platform": "ios",
               "participating": true, "in_range": in_range, "accuracy": "high",
               "reference": "pad", "background": true, "seq": 1, "sent_ms": T0})
    };
    for (user, device, name, in_range) in [
        ("operator", "prox-a", "operator's iPhone", true),
        ("viewer", "prox-b", "viewer's Pixel", false),
    ] {
        let (code, body) = call(
            app.clone(),
            "POST",
            "/api/proximity/report",
            Some(user),
            Some(report(device, name, in_range)),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }
    let pin = |mut value: Value| {
        pin_fields(&mut value, &["last_report_ms", "expires_ms", "remaining_s"]);
        value
    };
    let active = get_ok(app, "/api/proximity", Some("viewer")).await;
    assert_eq!(active["active"], true, "{active}");
    let id = active["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "operator's iPhone")
        .unwrap()["id"]
        .clone();
    out.add("proximity/status-active", pin(active));
    let (code, ignored) = call(
        app.clone(),
        "POST",
        "/api/proximity/ignore",
        Some("administrator"),
        Some(json!({"id": id, "minutes": 10, "reason": "phone left in the trailer", "confirm": true})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{ignored}");
    out.add("proximity/ignore", pin(ignored));
    crate::proximity_lock::TEST_PAD.with(|cell| cell.set(None));
    let no_pad = get_ok(app, "/api/proximity", Some("viewer")).await;
    // No pad: distance cannot be checked; the station only warns.
    assert_eq!(no_pad["active"], false, "{no_pad}");
    assert!(
        no_pad["warning"]
            .as_str()
            .is_some_and(|w| w.contains("distance cannot be checked")),
        "{no_pad}"
    );
    out.add("proximity/status-no-pad", pin(no_pad));
    let (code, _) = call(
        app.clone(),
        "PUT",
        "/api/proximity/settings",
        Some("administrator"),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}
/// Which Ground Station settings each account may change: a viewer, an
/// operator (command permission, `Abort` and `StationMode` allowed) and an
/// administrator.
pub(super) async fn settings_access(app: &axum::Router, out: &mut Fixtures) {
    use crate::settings_access::PATH;
    for (name, user) in [
        ("viewer", "viewer"),
        ("operator", "operator"),
        ("admin", "administrator"),
    ] {
        out.add(
            &format!("settings-access/{name}"),
            get_ok(app, PATH, Some(user)).await,
        );
    }
    // A confirmed change as the app reports it (audit row only): accepted
    // with 204 and no body; a viewer's report of a setting it may not
    // change is refused.
    let path = crate::settings_access::CONFIRMATIONS_PATH;
    let body = json!({
        "setting": "parameter:n2_regulator_set_psi",
        "from": "1000 psi",
        "to": "950 psi",
        "device": "Operator iPad"
    });
    let status = |user: &'static str| {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("Authorization", format!("Bearer {user}-token"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap().status().as_u16() }
    };
    let (accepted, refused) = (status("operator").await, status("viewer").await);
    assert_eq!((accepted, refused), (204, 403));
    out.add(
        "settings-access/confirmation",
        json!({"method": "POST", "path": path, "body": body, "status": accepted, "viewer_status": refused}),
    );
}
/// Station parameters (the generic Settings list): as an operator (may
/// edit) and a viewer (read only), a saved change, a value out of range, a
/// viewer's refused change, a stale revision and the audit. Returned to the
/// defaults afterwards.
pub(super) async fn station_parameters(app: &axum::Router, out: &mut Fixtures) {
    use crate::station_parameters::{AUDIT_PATH, PATH};
    let pin = |mut value: Value| {
        pin_fields(&mut value, &["updated_at_ms", "at_ms"]);
        value
    };
    out.add(
        "station-parameters/list-operator",
        get_ok(app, PATH, Some("operator")).await,
    );
    out.add(
        "station-parameters/list-viewer",
        get_ok(app, PATH, Some("viewer")).await,
    );
    let revision = get_ok(app, PATH, Some("operator")).await["revision"].clone();
    let body =
        |values: Value, revision: &Value| json!({"expected_revision": revision, "values": values});
    let (code, saved) = call(
        app.clone(),
        "PUT",
        PATH,
        Some("operator"),
        Some(body(
            json!({"n2o_regulator_set_psi": 650, "n2_regulator_set_psi": 900}),
            &revision,
        )),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{saved}");
    out.add("station-parameters/put-saved", pin(saved.clone()));
    let (code, invalid) = call(
        app.clone(),
        "PUT",
        PATH,
        Some("operator"),
        Some(body(
            json!({"n2o_regulator_set_psi": 5000}),
            &saved["revision"],
        )),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    out.add("station-parameters/put-invalid", invalid);
    let (code, forbidden) = call(
        app.clone(),
        "PUT",
        PATH,
        Some("viewer"),
        Some(body(
            json!({"n2o_regulator_set_psi": 700}),
            &saved["revision"],
        )),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{forbidden}");
    out.add("station-parameters/put-forbidden", forbidden);
    let (code, stale) = call(
        app.clone(),
        "PUT",
        PATH,
        Some("operator"),
        Some(body(json!({"n2o_regulator_set_psi": 700}), &revision)),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{stale}");
    out.add("station-parameters/put-conflict", pin(stale));
    out.add(
        "station-parameters/audit",
        pin(get_ok(app, AUDIT_PATH, Some("viewer")).await),
    );
    let (code, reset) = call(
        app.clone(),
        "PUT",
        PATH,
        Some("operator"),
        Some(body(
            json!({"n2o_regulator_set_psi": null, "n2_regulator_set_psi": null}),
            &saved["revision"],
        )),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reset}");
    crate::station_parameters::reset_for_test();
}
/// Board SD uploads without a recording id (docs/integration/external-board-sd-format.md):
/// the documented HTFP example matched to its fire, a repeat, a file no
/// capture covers (waiting for the operator), an invalid file, the waiting
/// list, and a board data upload token issued and listed.
pub(super) async fn board_sd_uploads(
    state: &Arc<AppState>,
    app: &axum::Router,
    out: &mut Fixtures,
) {
    const EXAMPLE: &str = include_str!("../../../docs/integration/examples/HTFP_LAUNCH_0001.CSV");
    // 30 days after the other fixtures' fires, so only this capture fits.
    const SHIFT: i64 = 30 * 86_400_000;
    let shifted = |days: i64| {
        EXAMPLE
            .lines()
            .map(|l| match l.split_once(',') {
                Some((ts, rest)) if ts.bytes().all(|b| b.is_ascii_digit()) => format!(
                    "{},{rest}",
                    ts.parse::<i64>().unwrap() + SHIFT + days * 86_400_000
                ),
                _ => l.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    let root = crate::recording_export::directory(state);
    let folder = crate::recording_store::events_dir(&root)
        .join("launch")
        .join("2027-02-14_08-00-00_launch");
    std::fs::create_dir_all(&folder).unwrap();
    let mut m =
        crate::burn_report::tests::manifest("2027-02-14_08-00-00_launch", "test_fire", json!({}));
    m.event_start_ms += SHIFT;
    m.event_end_ms += SHIFT;
    m.window_start_ms += SHIFT;
    m.window_end_ms += SHIFT;
    m.saved_at_ms += SHIFT;
    std::fs::write(
        folder.join(crate::recording_store::MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let post = |name: &str, text: String| {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/board_sd/uploads?filename={name}"))
            .header("Authorization", "Bearer administrator-token")
            .header("Content-Type", "text/csv")
            .body(Body::from(text))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };
    let pin = |mut value: Value| {
        pin_fields(&mut value, &["uploaded_ms", "created_ms", "expires_at_ms"]);
        value
    };
    let (status, matched) = post("HTFP_LAUNCH_0001.CSV", shifted(0)).await;
    assert_eq!(status, StatusCode::OK, "{matched}");
    out.add("board-sd/upload-matched", matched);
    let (status, again) = post("HTFP_LAUNCH_0001.CSV", shifted(0)).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    out.add("board-sd/upload-already", again);
    // A day later: no fire capture covers it.
    let later = shifted(1);
    let (status, none) = post("HTFP_LAUNCH_0002.CSV", later).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{none}");
    out.add("board-sd/upload-no-capture", none);
    let (status, invalid) = post(
        "HTFP_LAUNCH_0003.CSV",
        shifted(0).replace("format=external", "format=daq"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    out.add("board-sd/upload-invalid", invalid);
    out.add(
        "board-sd/uploads",
        pin(get_ok(app, "/api/board_sd/uploads", Some("administrator")).await),
    );
    let (status, mut grant) = call(
        app.clone(),
        "POST",
        "/api/admin/upload-tokens",
        Some("administrator"),
        Some(json!({"label": "HTFP UI", "ttl_hours": 720})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grant}");
    assert!(grant["token"].as_str().unwrap().starts_with("gsu1."));
    grant["token"] = json!("gsu1.TOKEN");
    let id = grant["id"].as_str().unwrap().to_owned();
    grant["id"] = json!("0123456789abcdef");
    out.add("board-sd/upload-token-issued", pin(grant));
    let mut list = get_ok(app, "/api/admin/upload-tokens", Some("administrator")).await;
    replace_text(&mut list, &[(id, "0123456789abcdef")]);
    out.add("board-sd/upload-tokens", pin(list));
}

/// `GET /api/station/site` (station_site.rs): from the station's own GPS, from
/// the configured launch site, and neither (404 with the reason). Built
/// through the real answer from synthetic inputs: the GPS cache is process-wide.
pub(super) fn station_site(out: &mut Fixtures) {
    use crate::antenna::{AltitudeReference, Fix};
    let gps = Fix {
        latitude: 31.7549,
        longitude: -102.0418,
        altitude_m: Some(887.4),
        altitude_reference: AltitudeReference::MeanSeaLevel,
        accuracy_m: Some(2.5),
        geoid_separation_m: None,
        age_ms: 900,
        stale: false,
        source: "GroundStation GPS".into(),
        manual: false,
    };
    let configured = crate::launch_site::Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    };
    out.add(
        "station/site-gps",
        crate::station_site::site(Some(&gps), Some(configured), T0).unwrap(),
    );
    out.add(
        "station/site-configured",
        crate::station_site::site(None, Some(configured), T0).unwrap(),
    );
    out.add(
        "station/site-none",
        json!({"site": null, "reason": crate::station_site::site(None, None, T0).unwrap_err()}),
    );
}
