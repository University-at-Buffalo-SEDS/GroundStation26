//! Transmitting the monitor's decisions: the relief valve packets and the
//! Actuator Board overpressure abort, and settling what was sent with the
//! runtime and the operator.
use super::*;

/// Transmit one step, in the order relief, main valve, Actuator Board, Abort.
pub(super) fn send(state: &Arc<AppState>, step: Step) -> Sent {
    let mut sent = Sent::default();
    // Work that holds the runtime may still apply what it decided before.
    sent.contended =
        step.relief && (state.gse.try_lock().is_err() || try_dispatch_gate().is_none());
    let router = state.topology_router.get();
    if !step.valves.is_empty() {
        match router {
            Some(router) => sent.failed = send_valves(state, router, &step.valves),
            None => sent.no_router = true,
        }
    }
    if step.ab_abort {
        sent.ab_abort = Some(send_ab_abort(state));
    }
    if step.abort {
        sent.abort = Some(send_abort(state));
    }
    sent.step = step;
    sent
}
/// The packets of the valve effects. An error ends them, after the best effort
/// closes of both supplies: never continue opening a supply after an error.
fn send_valves(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    valves: &[(usize, bool)],
) -> Option<String> {
    for &(index, open) in valves {
        let kind = crate::telemetry_schema::data_type(if index < 3 {
            "VALVE_COMMAND"
        } else {
            "ACTUATOR_COMMAND"
        });
        let payload = if open { OPEN[index] } else { CLOSE[index] };
        match queue_controller_with_stop_fence(state, router, kind, &[payload | 0x80]) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                log::error!("GSE command failed: {error}");
                for index in [4, 3] {
                    let _ = crate::telemetry_task::queue_automatic_controller_command(
                        router,
                        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                        CLOSE[index],
                    );
                }
                return Some(error.to_string());
            }
        }
        log::info!(
            "GSE overpressure command queued valve={} requested={} payload={payload:02x}",
            ["Pilot", "Vent", "Dump", "Nitrogen", "Nitrous"][index],
            if open { "open" } else { "closed" },
        );
        state.set_pending_umbilical_valve_state(KEYS[index], open);
    }
    None
}

/// What was sent, and what is still to be told to the runtime and the operator.
#[derive(Default)]
pub(super) struct Sent {
    pub(super) step: Step,
    pub(super) contended: bool,
    pub(super) failed: Option<String>,
    pub(super) no_router: bool,
    pub(super) ab_abort: Option<Result<bool, &'static str>>,
    pub(super) abort: Option<AbortOutcome>,
}
pub(super) enum AbortOutcome {
    Sent,
    NotAdmitted,
    NoRouter,
    /// Asked again with the next evaluation.
    Owed,
}
impl Sent {
    /// May wait for the GSE lock.
    pub(super) fn settle(self, state: &Arc<AppState>) {
        #[cfg(test)]
        if watch::PANIC_NEXT_SETTLE.swap(false, std::sync::atomic::Ordering::AcqRel) {
            panic!("test: settlement fails");
        }
        let step = self.step;
        if self.contended {
            drop(dispatch_gate());
        }
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            if !step.valves.is_empty() || matches!(self.ab_abort, Some(Ok(true))) {
                rt.effects_queued = true;
            }
            if self.failed.is_some() || self.no_router {
                if !crate::runtime_mode::is_hitl() {
                    rt.operational.saved.qualification.latch(if self.no_router {
                        Fault::TopologyLost
                    } else {
                        Fault::MissingTelemetry
                    });
                    rt.operational.running = false;
                    if !self.no_router {
                        rt.operational.qd = QdWait::default();
                        rt.operational.qd_launch_admission = None;
                    }
                    let _ = rt.operational.persist();
                }
                if !self.no_router {
                    rt.fill_trim = None;
                }
                rt.engine.fault(
                    now,
                    if self.no_router {
                        "No hardware command router is available"
                    } else {
                        "Command transport failed"
                    },
                );
            }
        }
        if self.contended {
            reassert(state);
        }
        if self.no_router {
            state.add_notification("GSE sequence failed: no hardware command router is available");
        } else if self.failed.is_some() {
            state
                .add_notification("GSE command transport failed. Verify supply valves are closed.");
        } else if let Some(message) = step.notification {
            let persistent = state.gse.lock().unwrap().engine.status.phase == Phase::Fault
                || message.starts_with(gse_sequence::FAILURE_PAUSE_PREFIX);
            state.add_notification_with_persistence(message, persistent);
        }
        if let Some(Err(refused)) = self.ab_abort {
            let _ = state.add_notification_with_persistence(refused.to_string(), true);
        }
        for alarm in step.alarms {
            let _ = state.add_notification_with_persistence(alarm, true);
        }
        match self.abort {
            None | Some(AbortOutcome::Owed) => {}
            Some(AbortOutcome::Sent) => {
                crate::sequences::refresh_action_policy_now(state);
                state.broadcast_action_policy_snapshot();
            }
            Some(AbortOutcome::NoRouter) => {
                let _ = state.add_notification_with_persistence(
                    "Tank overpressure Abort could not be sent: no hardware command router"
                        .to_string(),
                    true,
                );
            }
            Some(AbortOutcome::NotAdmitted) => {
                let _ = state.add_notification_with_persistence(
                    "Tank overpressure Abort was not admitted (already aborted, Stop pending or launch admitted); dump and vent remain open".to_string(),
                    true,
                );
            }
        }
    }
}
/// The relief commands went out while other work held the runtime or the
/// dispatch gate, and that work may have queued what it had already decided
/// (a supply opening, a vent closing) after them. Automation is retired now:
/// command the relief once more.
pub(super) fn reassert(state: &Arc<AppState>) {
    let protection = &state.gse.overpressure;
    let _turn = leaf(&protection.0.turn);
    let mut valves = RELIEF.to_vec();
    let now = protection.published().now();
    match protection
        .lock()
        .latch
        .as_ref()
        .filter(|latch| latch.relief_commanded)
        .map(|latch| latch.abort)
    {
        // Only inside its window: once it has passed the main valve is
        // closed for good, whatever comes later.
        Some(AbortStage::PilotOpen { until_ms }) if now < until_ms => valves.push((0, true)),
        Some(_) => {}
        None => return,
    }
    if burning(state).is_none_or(|(burn, _)| burn.start) {
        return;
    }
    if let Some(router) = state.topology_router.get() {
        let _ = send_valves(state, router, &valves);
        let _ = crate::telemetry_task::dispatch_abort_tx(router);
    }
}

/// Queue the Actuator Board overpressure abort through the same controller
/// fence as the automatic supply closes. It is an abort-safe direction (all
/// AB outputs off), so a pending Stop never holds it back. Recorded on the
/// latch only once queued, so a later abort stage retries a failed send.
// Safety catalog (About safety): overpressure-relief, overpressure-abort. Keep backend/src/safety_catalog_rules.rs in step.
fn send_ab_abort(state: &Arc<AppState>) -> Result<bool, &'static str> {
    let Some(router) = state.topology_router.get() else {
        return Err(
            "Tank overpressure: Actuator Board abort could not be sent: no hardware command router",
        );
    };
    let queued = queue_controller_with_stop_fence(
        state,
        router,
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        &[AB_ABORT_PAYLOAD],
    );
    match queued {
        Ok(true) => {
            log::warn!(
                "tank overpressure: Actuator Board abort queued payload={AB_ABORT_PAYLOAD:02x}"
            );
            if let Some(latch) = &mut state.gse.overpressure.lock().latch {
                latch.ab_abort_sent = true;
            }
            Ok(true)
        }
        Ok(false) => {
            log::error!("tank overpressure: Actuator Board abort not admitted");
            Ok(false)
        }
        Err(error) => {
            log::error!("tank overpressure: Actuator Board abort failed: {error:?}");
            Err("Tank overpressure: Actuator Board abort could not be sent")
        }
    }
}
