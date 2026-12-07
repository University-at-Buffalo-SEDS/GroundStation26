//! IGT notices, status rows, health observation and launch/phase refusals.

use super::*;

/// What changed between two reports, as operator notices.
pub(super) fn transition_notices(
    previous: Option<Report>,
    next: Report,
    igt_active: bool,
) -> Vec<Notice> {
    let mut notices = Vec::new();
    let prev = previous.unwrap_or(Report::UNSUPPORTED);
    if !igt_active {
        // An FC in ground-test mode under a flight station is never expected.
        if next.supported && next.mode != FcMode::Off && (prev.mode != next.mode || !prev.supported)
        {
            notices.push(Notice::Warning(format!(
                "FC reports integrated ground test mode {} while the station is in {} mode. Send IgtExit from an Integrated ground test station or reset the FC to Startup.",
                next.mode.label(),
                crate::runtime_mode::label(crate::runtime_mode::current())
            )));
        }
        return notices;
    }
    // The image itself is shown by the image notice (sync_image_notice).
    if !next.supported {
        return notices;
    }
    if next.mode != prev.mode {
        let pyro = if next.live_pyro {
            "LIVE PYRO armed"
        } else {
            "pyro DRY-RUN"
        };
        notices.push(match next.mode {
            FcMode::Validating => Notice::Info(
                "FC ground test entered: validating the SD-card replay files (pyro DRY-RUN).".into(),
            ),
            FcMode::Ready => Notice::Info(format!(
                "FC ground test Ready: replay files validated; {pyro}."
            )),
            FcMode::Sim => Notice::Info(format!(
                "FC ground test: SIMULATED flight started; the FC flies replayed IMU, barometer and GPS data ({pyro})."
            )),
            FcMode::Done => Notice::Info(
                "FC ground test: replayed flight done (landed or data ended); the FC is back on real sensors and real GPS."
                    .into(),
            ),
            FcMode::Fault => Notice::Warning(format!(
                "FC ground test fault: {} (code {}). The FC flies real sensor data; Launch stays refused until IGT is Ready.",
                reason_text(next.reason),
                next.reason
            )),
            FcMode::Off if matches!(prev.mode, FcMode::Ready | FcMode::Sim) => Notice::Warning(
                "FC ground test left: FC mode Off (IgtExit, Stop, Abort or an FC reset). The FC runs on real sensors with normal pyro.".into(),
            ),
            FcMode::Off => Notice::Info(
                "FC ground test left: FC mode Off (IgtExit, Stop, Abort or an FC reset).".into(),
            ),
        });
    } else if next.reason != prev.reason && next.reason != 0 && next.mode == FcMode::Fault {
        notices.push(Notice::Warning(format!(
            "FC ground test fault: {} (code {}).",
            reason_text(next.reason),
            next.reason
        )));
    }
    if next.reason != prev.reason && informational(next.reason) && next.mode != FcMode::Fault {
        notices.push(Notice::Info(format!(
            "FC ground test: {}.",
            reason_text(next.reason)
        )));
    }
    if next.mode != FcMode::Off
        && prev.supported
        && prev.mode == next.mode
        && next.live_pyro != prev.live_pyro
    {
        notices.push(if next.live_pyro {
            Notice::Warning(
                "FC ground test: LIVE PYRO armed; the drogue and main outputs will fire.".into(),
            )
        } else {
            Notice::Info("FC ground test: pyro back to DRY-RUN.".into())
        });
    }
    if prev.gps_simulated
        && !next.gps_simulated
        && matches!(next.mode, FcMode::Done | FcMode::Sim | FcMode::Fault)
    {
        notices.push(Notice::Info("FC ground test: GPS switched to real.".into()));
    }
    notices
}
pub(super) fn raise(state: &AppState, notices: Vec<Notice>) {
    for notice in notices {
        match notice {
            Notice::Info(text) => {
                log::info!("{text}");
                crate::web::emit_notification_warning(state, text);
            }
            Notice::Warning(text) => {
                log::warn!("{text}");
                crate::web::emit_warning(state, text.clone());
                state.add_temporary_notification(text);
            }
        }
    }
}
pub(crate) fn status_row(status: &Status) -> crate::telemetry_db::DbWrite {
    crate::telemetry_db::DbWrite::Telemetry {
        timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        source_timestamp_ms: None,
        data_type: "GS_IGT".into(),
        sender_id: "GS".into(),
        values_json: None,
        payload_json: serde_json::to_string(status).unwrap_or_default(),
    }
}
/// Rows written at the start of every recording: the station mode (with
/// `igt_active` and the IGT settings), and while the integrated ground test is
/// active (IGT mode, or HITL with the replay) the FC status the recording
/// starts from.
pub(crate) fn recording_start_rows(state: &AppState) -> Vec<crate::telemetry_db::DbWrite> {
    let mode = crate::runtime_mode::current();
    let settings = state.igt.settings();
    let active = igt_active(state);
    let mut rows = vec![crate::telemetry_db::DbWrite::Telemetry {
        timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        source_timestamp_ms: None,
        data_type: "GS_STATION_MODE".into(),
        sender_id: "GS".into(),
        values_json: None,
        payload_json: json!({
            "mode": crate::station_mode_switch::mode_id(mode),
            "igt_active": active,
            "mock_wet_dress": settings.mock_wet_dress,
            "hitl_replay": settings.hitl_replay,
            // Where the data comes from, so a replay of any recording (not
            // only a capture with a manifest) shows the simulated-firmware
            // or flight-sim banner it was recorded under.
            "provenance": crate::firmware_sim_mode::provenance(),
            "firmware_sim": crate::firmware_sim_mode::enabled(),
        })
        .to_string(),
    }];
    if active {
        rows.push(status_row(&state.igt.status()));
    }
    rows
}
pub(crate) fn publish(state: &AppState) {
    sync_image_notice(state);
    crate::recording_store::level(
        state,
        crate::recording_store::EventKind::GroundTest,
        "igt",
        igt_active(state),
        "Integrated ground test",
        "Left the integrated ground test",
    );
    let Some(status) = state.igt.publish() else {
        return;
    };
    // Recorded on every change; the raw BOARD_HEALTH is recorded too.
    let _ = state
        .db_queue_tx
        .try_send(crate::telemetry_db::DbQueueItem::Write(status_row(&status)));
    // The sequence loop re-derives the action policy (Ground test controls,
    // IGT Launch) on its next tick; the mission phase's SIMULATED tag now.
    crate::mission_phase::refresh(state);
}
/// An FC BOARD_HEALTH report arrived.
pub(crate) fn observe_health(state: &AppState, words: &[u32]) {
    fc_sd::observe_health(state, words);
    let Some(report) = decode(words) else {
        publish(state);
        return;
    };
    let notices = state.igt.observe(
        report,
        Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    raise(state, notices);
    publish(state);
}
/// Every 250 ms (mission_phase service): follows a station mode switch.
pub(crate) fn tick(state: &AppState) {
    publish(state);
}
// ---------------------------------------------------------------------------
// Gates

pub(super) fn launched(state: &AppState) -> bool {
    use std::sync::atomic::Ordering;
    state.launch_indicator_latched()
        || state
            .launch_sequence_command_pending
            .load(Ordering::Acquire)
        || (state.local_flight_state_snapshot() as u8) >= FlightState::Launch as u8
            && state.local_flight_state_snapshot() != FlightState::Aborted
}
/// Test fixtures: the FC reports ground test Ready now, while the
/// integrated ground test is active (elsewhere a ground-test image would
/// latch Launch closed, so the fixture leaves the FC unreported).
#[cfg(test)]
pub(crate) fn ready_for_test(state: &AppState) {
    if !igt_active(state) {
        return;
    }
    let ready = Report {
        mode: FcMode::Ready,
        ..Report::UNSUPPORTED
    };
    state.igt.observe(
        Report {
            supported: true,
            ..ready
        },
        Instant::now(),
        1,
    );
}
pub(crate) fn launch_ready(state: &AppState) -> bool {
    launch_refusal(state).is_none()
}
pub(crate) fn is_igt_command(cmd: &TelemetryCommand) -> bool {
    matches!(
        cmd,
        TelemetryCommand::IgtEnter
            | TelemetryCommand::IgtLivePyro
            | TelemetryCommand::IgtDryRun
            | TelemetryCommand::IgtExit
            | TelemetryCommand::IgtThrust
    )
}
