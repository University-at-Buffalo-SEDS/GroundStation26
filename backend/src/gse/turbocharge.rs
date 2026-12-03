//! Separate firmware-psi lane and operator-requested, bounded nitrogen top-up.
use super::*;
use gse_sequence::turbocharge::{Context, Controller};

pub(crate) fn observe_valve_pressure_ingress(
    state: &AppState,
    sender: &str,
    rows: &[(String, Vec<Option<f32>>)],
    source_ms: i64,
    receipt: ValveReceipt,
) {
    if source_ms < 0
        || receipt.network_ms < 0
        || sender != crate::types::Board::ValveBoard.sender_id()
    {
        return;
    }
    let Some((_, values)) = rows
        .iter()
        .find(|(kind, _)| kind == crate::telemetry_schema::OX_TANK_PRESSURE)
    else {
        return;
    };
    // NaN, negative or the 2000 psi clamp: no pressure (overpressure::valid_psi).
    let value = values
        .first()
        .copied()
        .flatten()
        .filter(|v| super::overpressure::valid_psi(*v));
    let mut rt = state.gse.lock().unwrap();
    let source = Stamp::new(receipt.source_epoch, source_ms);
    if rt.last_valve_pressure_source_ms.is_some_and(|last| {
        source < last && (source.ms < 1_577_836_800_000 || last.ms < 1_577_836_800_000)
    }) {
        rt.valve_pressure = None;
        rt.turbo_evidence = None;
        rt.valve_pressure_epoch = rt.valve_pressure_epoch.saturating_add(1);
        // A backwards capture is never fresh evidence, including boot-clock reset.
        rt.last_valve_pressure_source_ms = None;
        return;
    }
    let now = rt.now();
    if let Some(at_ms) = scalar_capture_at(
        rt.clock,
        now,
        Some(source_ms),
        receipt,
        &mut rt.last_valve_pressure_source_ms,
    ) {
        rt.valve_pressure = value.map(|value| Sample { value, at_ms });
    }
}
pub(crate) fn mass_calibration_signature(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> [u8; 32] {
    let bytes = serde_json::to_vec(cfg).expect("serializable loadcell calibration");
    ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .try_into()
        .unwrap()
}
fn mass_binding_current(state: &AppState, rt: &Runtime) -> bool {
    rt.mass_calibration
        == Some(mass_calibration_signature(
            &state.loadcell_calibration.lock().unwrap(),
        ))
}
fn route_binding(state: &AppState) -> Vec<(String, Vec<String>)> {
    let Some(router) = state.topology_router.get() else {
        return Vec::new();
    };
    let owners = [
        crate::telemetry_schema::endpoint("VALVE_BOARD"),
        crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
    ];
    let mut routes: Vec<_> = router
        .export_topology()
        .routes
        .into_iter()
        .filter_map(|route| {
            let mut endpoints: Vec<_> = route
                .reachable_endpoints
                .iter()
                .filter(|e| owners.contains(e))
                .map(|e| e.as_str().to_string())
                .collect();
            endpoints.sort();
            (!endpoints.is_empty()).then(|| (format!("{}", route.side_id), endpoints))
        })
        .collect();
    routes.sort();
    routes
}
/// Preserve every original serialized field/order. Only the newly added inert
/// Cold Flow preference is outside the existing Turbocharge evidence context.
pub(super) fn config_for_binding(config: &Config) -> serde_json::Value {
    let value = serde_json::json!(config);
    let object = value.as_object().unwrap();
    let mut filtered = serde_json::Map::new();
    for (key, value) in object {
        if !matches!(
            key.as_str(),
            "cold_flow_target_psi"
                | "overpressure_relief_psi"
                | "overpressure_abort_psi"
                | "overpressure_pilot_ms"
                | "tank_rating_psi"
        ) {
            filtered.insert(key.clone(), value.clone());
        }
    }
    serde_json::Value::Object(filtered)
}
pub(super) fn only_cold_target_changed(a: &Config, b: &Config) -> bool {
    a.cold_flow_target_psi != b.cold_flow_target_psi
        && a.nitrogen_target_psi == b.nitrogen_target_psi
        && a.nitrogen_steps == b.nitrogen_steps
        && a.fill_overfill_kg == b.fill_overfill_kg
        && a.fill_tolerance_kg == b.fill_tolerance_kg
        && a.fill_settle_ms == b.fill_settle_ms
        && a.launch_mass_min_kg == b.launch_mass_min_kg
        && a.launch_mass_max_kg == b.launch_mass_max_kg
        && a.turbocharge_max_added_mass_kg == b.turbocharge_max_added_mass_kg
        && a.turbocharge_pressure_deadband_psi == b.turbocharge_pressure_deadband_psi
        && a.pressure_step_psi == b.pressure_step_psi
        && a.pressure_ceiling_psi == b.pressure_ceiling_psi
        && a.maximum_zero_offset_psi == b.maximum_zero_offset_psi
        && a.dry_self_test_confirmed == b.dry_self_test_confirmed
        && a.grouped_panel == b.grouped_panel
}
/// Existing context comparison, used only by inactive configuration saving.
/// Calibration/targets/routes/capture epochs and qualification generation all
/// remain bound; an inert preference cannot preserve an already-invalid context.
pub(super) fn evidence_context_current(state: &AppState, rt: &Runtime) -> bool {
    rt.turbo_evidence
        .as_ref()
        .is_none_or(|e| e.valid() && e.context == context(state, rt))
}
fn capture_binding(
    state: &AppState,
    rt: &Runtime,
) -> (
    serde_json::Value,
    [u8; 32],
    crate::fill_targets::FillTargetsConfig,
) {
    let configured = state.fill_targets.lock().unwrap().clone();
    let calibration = state.loadcell_calibration.lock().unwrap().clone();
    let targets =
        crate::flight_sim::effective_fill_targets(configured, *state.state.lock().unwrap());
    let signature = mass_calibration_signature(&calibration);
    let binding = serde_json::json!({"config":config_for_binding(&rt.engine.config),"targets":targets,"calibration":calibration,
        "pressure_source":"VB/OX_TANK_PRESSURE/firmware_psi","pressure_capture_epoch":rt.valve_pressure_epoch,"mass_capture_epoch":rt.mass_source_epoch,"routes":route_binding(state)});
    (binding, signature, targets)
}
#[cfg(test)]
pub(super) fn fixture_context(state: &AppState, rt: &Runtime) -> Context {
    context(state, rt)
}
fn context(state: &AppState, rt: &Runtime) -> Context {
    context_from_binding(state, rt, &capture_binding(state, rt).0)
}
fn context_from_binding(state: &AppState, _rt: &Runtime, binding: &serde_json::Value) -> Context {
    let bytes = serde_json::to_vec(binding).expect("serializable GSE binding");
    let mut configuration = [0; 32];
    configuration.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref());
    let qualification_generation = if crate::runtime_mode::is_hitl() {
        0
    } else {
        _rt.operational.saved.qualification.generation()
    };
    Context {
        reset_generation: super::automatic_generation(state),
        qualification_generation,
        configuration,
    }
}
fn input(rt: &Runtime, input: Inputs) -> Inputs {
    Inputs {
        pressure: rt.valve_pressure,
        ..input
    }
}
fn routes_current(state: &AppState) -> bool {
    let Some(router) = state.topology_router.get() else {
        return false;
    };
    let routes = router.export_topology();
    ["VALVE_BOARD", "ACTUATOR_BOARD"].into_iter().all(|name| {
        routes.routes.iter().any(|side| {
            side.reachable_endpoints
                .contains(&crate::telemetry_schema::endpoint(name))
        })
    }) && [
        crate::types::Board::ValveBoard,
        crate::types::Board::ActuatorBoard,
        crate::types::Board::DaqBoard,
        crate::types::Board::GatewayBoard,
    ]
    .into_iter()
    .all(|b| state.operational_board_recent(b, gse_sequence::FILL_BOARD_RECENT_MS))
}

fn prerequisites(state: &AppState, rt: &Runtime, input: Inputs) -> bool {
    if super::manual_stop_pending(state)
        || matches!(super::automatic_generation(state), 0 | u64::MAX)
        || !mass_binding_current(state, rt)
        || !input.prelaunch
        || !input.interlock
        || state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
        || (rt.turbo_inventory_pending && rt.turbo_evidence.is_none())
        || rt.turbocharge.is_some()
        || rt.fill_trim.is_some()
        || !rt.engine.nitrous_session()
        || rt.engine.status.phase != Phase::Paused
    {
        return false;
    }
    if !routes_current(state) {
        return false;
    }
    if !crate::runtime_mode::is_hitl()
        && (!rt.operational.topology_stable
            || !rt.operational.startup_configured
            || !rt.operational.saved.pending_checklists.is_empty()
            || !crate::checklists::paired::qualification_allowed(
                rt.operational.saved.checklist_digest.as_deref(),
                rt.operational.has_checklist_evidence(),
            )
            || rt.operational.persist_error.is_some()
            || !rt
                .operational
                .saved
                .qualification
                .completed(Milestone::FillTarget)
            || rt.operational.saved.qualification.fault().is_some()
            || rt.operational.saved.automatic_abort_claimed)
    {
        return false;
    }
    true
}
/// Why Turbocharge cannot be configured to run, if a setting is the reason.
pub(super) fn configuration_reason(rt: &Runtime) -> Option<&'static str> {
    if rt.engine.config.turbocharge_max_added_mass_kg.is_none() {
        Some("Configure maximum added nitrogen mass before Turbocharge")
    } else if rt.turbo_inventory_pending && rt.turbo_evidence.is_none() {
        Some(
            "Interrupted nitrogen accounting requires a verified liquid fill or explicit reset/requalification",
        )
    } else {
        None
    }
}
pub(super) fn allowed(state: &AppState, rt: &Runtime, original: Inputs) -> bool {
    if !prerequisites(state, rt, original) {
        return false;
    }
    let (binding, signature, targets) = capture_binding(state, rt);
    if rt.mass_calibration != Some(signature) {
        return false;
    }
    let target = targets.nitrous;
    Controller::start_with_inventory(
        &rt.engine.config,
        target.target_mass_kg,
        target.target_pressure_psi,
        input(rt, original),
        rt.fresh_mass(original.now_ms),
        context_from_binding(state, rt, &binding),
        rt.turbo_evidence.as_ref(),
    )
    .is_ok()
}
pub(super) fn request(state: &Arc<AppState>) {
    let progress_reserved = super::progress::reserve(state);
    let policy = state.action_policy_snapshot();
    let result = (|| -> Result<Effects, String> {
        let mut rt = state.gse.lock().unwrap();
        let original = rt.input(prelaunch(state), super::interlock(state, &policy));
        if !prerequisites(state, &rt, original) {
            return Err("Turbocharge requires paused qualified inventory, fresh routes and interlocks; interrupted nitrogen accounting requires requalification/reset".into());
        }
        let (binding, signature, targets) = capture_binding(state, &rt);
        if rt.mass_calibration != Some(signature) {
            return Err("Fresh mass must use the captured current calibration".into());
        }
        let target = targets.nitrous;
        let reporting_input = input(&rt, original);
        let reporting_mass = rt.fresh_mass(original.now_ms);
        let (controller, effects) = Controller::start_with_inventory(
            &rt.engine.config,
            target.target_mass_kg,
            target.target_pressure_psi,
            reporting_input,
            reporting_mass,
            context_from_binding(state, &rt, &binding),
            rt.turbo_evidence.as_ref(),
        )?;
        rt.turbo_binding = Some(binding);
        write_audit(&rt, "pending", None, Some(controller.inventory_anchor()))?;
        rt.turbo_inventory_pending = true;
        if !crate::runtime_mode::is_hitl() {
            let generation = rt.operational.saved.qualification.generation();
            rt.operational
                .saved
                .qualification
                .begin_fill(generation)
                .map_err(str::to_string)?;
            rt.operational.persist()?;
        }
        let reporting_controller = controller.progress_observation();
        rt.turbocharge = Some(controller);
        rt.engine.manual_override();
        rt.engine.claimed = true;
        rt.engine.status.phase = Phase::Turbocharge;
        rt.engine.status.current_step_psi = target.target_pressure_psi;
        rt.engine.status.message = "Turbocharge: confirming all five valves closed".into();
        rt.progress_start(
            progress_reserved,
            crate::sequence_progress::Kind::Turbocharge,
            original,
        );
        let reporting_view = rt.engine.progress_observation(reporting_input);
        rt.progress.observe_turbo(
            reporting_controller,
            reporting_view,
            reporting_mass,
            reporting_input.now_ms,
            None,
            crate::sequence_progress_service::now_ms(),
        );
        Ok(effects)
    })();
    match result {
        Ok(effects) => apply(state, effects),
        Err(reason) => {
            state.gse.lock().unwrap().engine.status.message = reason.clone();
            state.add_temporary_notification(reason);
        }
    }
}
fn audit_path(rt: &Runtime) -> Result<std::path::PathBuf, String> {
    #[cfg(test)]
    {
        rt.turbo_audit_path
            .clone()
            .ok_or("Turbocharge audit fixture path missing".into())
    }
    #[cfg(not(test))]
    {
        let _ = rt;
        Ok(config_path().with_file_name("gse_turbocharge_evidence.json"))
    }
}
pub(super) fn restore_pending_inventory(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    // Never restore chemical inventory authority from a prior process/epoch.
    // Even a malformed record remains an explicit requalification barrier.
    if audit_path(&rt).is_ok_and(|path| path.exists()) {
        rt.turbo_inventory_pending = true;
    }
}
pub(super) fn liquid_inventory_requalified(rt: &mut Runtime) -> Result<(), String> {
    if !rt.turbo_inventory_pending {
        return Ok(());
    }
    let path = audit_path(rt)?;
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    rt.turbo_inventory_pending = false;
    rt.turbo_evidence = None;
    if !crate::runtime_mode::is_hitl() {
        rt.operational.saved.turbocharge = None;
        rt.operational.saved.turbocharge_binding = None;
    }
    Ok(())
}
fn write_audit(
    rt: &Runtime,
    phase: &str,
    evidence: Option<&gse_sequence::turbocharge::Evidence>,
    anchor: Option<Sample>,
) -> Result<(), String> {
    let path = audit_path(rt)?;
    let record = serde_json::json!({"version":1,"state":phase,"evidence":evidence,"prior_evidence":rt.turbo_evidence,"original_inventory":anchor.map(|s|serde_json::json!({"kg":s.value,"at_ms":s.at_ms})),"binding":rt.turbo_binding,
        "mass_source_timestamp_ms":rt.last_mass_source_ms.map(|s|s.ms),"pressure_source_timestamp_ms":rt.last_valve_pressure_source_ms.map(|s|s.ms),
        "recorded_at_ms":crate::telemetry_task::get_current_timestamp_ms(),"pressure_units":"valve-board psi","mass_units":"calibrated kg"});
    let bytes = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
    if bytes.len() > 65536 {
        return Err("Turbocharge audit record exceeds its bounded size".into());
    }
    let parent = path
        .parent()
        .ok_or("Turbocharge audit path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("upload");
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        std::fs::File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result.map_err(|e| e.to_string())
}
/// A pressure plateau stops liquid admission but never qualifies missing mass.
pub(super) fn pressure_cutoff(rt: &mut Runtime, input: Inputs) -> Option<Effects> {
    if !matches!(rt.engine.status.phase, Phase::FillSetup | Phase::Filling)
        || !rt.ground_station_control
        || !rt.engine.nitrous_target_psi.is_finite()
        || rt.engine.nitrous_target_psi <= 0.0
        || !rt.valve_pressure.is_some_and(|p| {
            p.value.is_finite()
                && p.at_ms <= input.now_ms
                && input.now_ms - p.at_ms <= 2000
                && p.value >= rt.engine.nitrous_target_psi
        })
    {
        return None;
    }
    if !crate::runtime_mode::is_hitl() {
        rt.operational.target_reached = None;
    }
    let effects = rt.engine.request(Action::PauseFill, input).ok();
    if effects.is_some() {
        rt.progress_observe(
            input,
            crate::sequence_progress_projection::Cause::PauseAccepted,
        );
    }
    effects
}
fn invalidate_for_manual_stop(rt: &mut Runtime) -> bool {
    let changed = rt.turbocharge.take().is_some()
        | rt.turbo_evidence.take().is_some()
        | rt.turbo_binding.is_some();
    let owned =
        changed || rt.turbo_inventory_pending || rt.engine.status.phase == Phase::Turbocharge;
    if owned {
        rt.progress.complete(
            crate::sequence_progress_projection::TerminalProof::Interrupted,
            crate::sequence_progress_service::now_ms(),
        );
    }
    if changed {
        // Manual Stop owns all resulting physical effects. Keep the durable
        // inventory barrier; cancellation cannot certify prior mass movement.
        rt.turbo_binding = None;
        if !crate::runtime_mode::is_hitl() {
            rt.operational.saved.turbocharge = None;
            rt.operational.saved.turbocharge_binding = None;
            if rt
                .operational
                .saved
                .qualification
                .completed(Milestone::FillTarget)
            {
                let generation = rt.operational.saved.qualification.generation();
                let _ = rt.operational.saved.qualification.begin_fill(generation);
            }
            let _ = rt.operational.persist();
        }
        rt.engine.status.message =
            "Manual Stop pending; Turbocharge cancelled and inventory requires requalification"
                .into();
    }
    owned
}
pub(super) fn tick(state: &Arc<AppState>, interlock: bool) -> bool {
    if super::manual_stop_pending(state) {
        return invalidate_for_manual_stop(&mut state.gse.lock().unwrap());
    }
    let effects = {
        let mut rt = state.gse.lock().unwrap();
        let blocked = !crate::runtime_mode::is_hitl()
            && (rt.operational.saved.qualification.fault().is_some()
                || rt.operational.saved.automatic_abort_claimed);
        if blocked || rt.engine.status.phase == Phase::Fault {
            let active = rt.turbocharge.take().is_some();
            if active {
                rt.progress.complete(crate::sequence_progress_projection::TerminalProof::Failed{message:"Turbocharge stopped by the current qualification or fault gate; verify actual output reports.".into()},crate::sequence_progress_service::now_ms());
            }
            rt.turbo_evidence = None;
            return active;
        }
        let Some(mut controller) = rt.turbocharge.take() else {
            return false;
        };
        rt.engine.status.valves = rt.valves.map(|v| v.map(|v| v.open));
        let original = rt.input(
            prelaunch(state),
            interlock
                && routes_current(state)
                && rt.valve_pressure_epoch != u64::MAX
                && rt.mass_source_epoch != u64::MAX,
        );
        let reporting_input = input(&rt, original);
        let reporting_mass = rt
            .fresh_mass(original.now_ms)
            .filter(|_| mass_binding_current(state, &rt));
        let update = controller.tick(reporting_input, reporting_mass, context(state, &rt));
        let reporting_view = rt.engine.progress_observation(reporting_input);
        rt.progress.observe_turbo(
            controller.progress_observation(),
            reporting_view,
            reporting_mass,
            reporting_input.now_ms,
            update.cancelled.as_deref(),
            crate::sequence_progress_service::now_ms(),
        );
        if update.severe_pressure {
            rt.turbo_evidence = None;
            if !crate::runtime_mode::is_hitl() {
                rt.operational
                    .saved
                    .qualification
                    .latch(Fault::UnsafePressure);
                rt.operational.running = false;
                let _ = rt.operational.persist();
            }
            let effects = rt
                .engine
                .fault(original.now_ms, "Turbocharge pressure ceiling reached");
            drop(rt);
            apply(state, effects);
            return true;
        }
        if let Some(evidence) = update.completed {
            if super::manual_stop_pending(state) {
                invalidate_for_manual_stop(&mut rt);
                return true;
            }
            if let Err(error) = write_audit(&rt, "complete", Some(&evidence), None) {
                rt.turbo_evidence = None;
                rt.engine.status.phase = Phase::Paused;
                rt.engine.status.message =
                    format!("Turbocharge closed; audit storage failed: {error}");
                rt.progress_failed_current();
                return true;
            }
            if !crate::runtime_mode::is_hitl() {
                let generation = rt.operational.saved.qualification.generation();
                if let Err(error) = rt
                    .operational
                    .saved
                    .qualification
                    .complete(Milestone::FillTarget, generation)
                {
                    rt.turbo_evidence = None;
                    rt.engine.status.phase = Phase::Paused;
                    rt.engine.status.message =
                        format!("Turbocharge closed; qualification changed: {error}");
                    rt.progress_failed_current();
                    return true;
                }
                rt.operational.saved.turbocharge = Some(evidence.clone());
                rt.operational.saved.turbocharge_binding = Some(serde_json::json!({
                    "configuration":rt.turbo_binding,"pressure_source_timestamp_ms":rt.last_valve_pressure_source_ms.map(|s|s.ms),
                    "mass_source_timestamp_ms":rt.last_mass_source_ms.map(|s|s.ms),"recorded_at_ms":crate::telemetry_task::get_current_timestamp_ms(),
                    "pressure_units":"valve-board psi","mass_units":"calibrated kg",
                }));
                if let Err(error) = rt.operational.persist() {
                    rt.turbo_evidence = None;
                    rt.engine.status.phase = Phase::Paused;
                    rt.engine.status.message =
                        format!("Turbocharge closed; evidence storage failed: {error}");
                    rt.progress_failed_current();
                    return true;
                }
            }
            rt.turbo_evidence = Some(evidence);
            rt.progress_pass(
                crate::sequence_progress::Kind::Turbocharge,
                format!("turbocharge-audit:{}", original.now_ms),
            );
            rt.engine.status.phase = Phase::Paused;
            rt.engine.status.message =
                "Turbocharge complete: nitrogen closed, fresh mass settled".into();
        } else if let Some(reason) = update.cancelled {
            rt.turbo_evidence = None;
            rt.engine.status.message = reason.clone();
            // Controller cancellation requests closes only, never Abort, dump
            // or launch. Engine owns the ordinary ACK-gated pause continuation.
            if !update.effects.valves.is_empty() {
                let reason = reason.trim_end_matches("; pausing").to_string();
                let effects = super::pause_for_failure(&mut rt, original, &reason);
                if !crate::runtime_mode::is_hitl() {
                    rt.operational.run_generation = rt.operational.saved.qualification.generation();
                }
                drop(rt);
                apply(state, effects);
                return true;
            }
            rt.engine.status.phase = Phase::Paused;
        } else {
            rt.engine.status.message =
                format!("Turbocharge: {:?} (valve-board psi)", controller.phase());
            rt.turbocharge = Some(controller);
        }
        update.effects
    };
    apply(state, effects);
    true
}
fn inventory_matches(state: &AppState, rt: &Runtime, mass: Sample) -> bool {
    mass_binding_current(state, rt)
        && rt.turbo_evidence.as_ref().is_some_and(|e| {
            e.accepts_mass(
                context(state, rt),
                mass,
                rt.now(),
                rt.engine.config.fill_tolerance_kg,
            )
        })
}
/// A completed/interrupted Turbo hold retains the SAME raw pressure authority.
/// Unavailable telemetry holds CLOSED; only actual fresh overpressure invokes
/// the established severe relief policy. Never substitute calibrated IADC.
pub(super) fn guard_closed_pressure(state: &Arc<AppState>) -> bool {
    let mut rt = state.gse.lock().unwrap();
    if !rt.turbo_inventory_pending
        || !matches!(rt.engine.status.phase, Phase::Paused | Phase::PauseSetup)
    {
        return false;
    }
    if !prelaunch(state)
        || state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    {
        return true;
    }
    let now = rt.now();
    let pressure = rt
        .valve_pressure
        .filter(|p| p.value.is_finite() && p.at_ms <= now && now - p.at_ms <= 2000);
    let limit = rt.engine.config.pressure_limit(
        state.fill_targets_snapshot().nitrous.target_pressure_psi,
        50.0,
    );
    if pressure
        .zip(limit.as_ref().ok().copied())
        .is_some_and(|(p, limit)| p.value >= limit)
        && (!rt.ground_station_control || rt.manual_control)
    {
        // Overfill relief belongs to automatic fill only; overpressure
        // protection (overpressure.rs) still applies in every mode.
        rt.engine.status.message =
            "Nitrous overfill warning: valve-board pressure is at the fill limit under manual control; no automatic dump".into();
        return false;
    }
    if pressure
        .zip(limit.as_ref().ok().copied())
        .is_some_and(|(p, limit)| p.value >= limit)
    {
        rt.turbo_evidence = None;
        if !crate::runtime_mode::is_hitl() {
            rt.operational
                .saved
                .qualification
                .latch(Fault::UnsafePressure);
            rt.operational.running = false;
            let _ = rt.operational.persist();
        }
        let effects = rt
            .engine
            .fault(now, "Valve-board Turbocharge pressure ceiling reached");
        drop(rt);
        apply(state, effects);
        return true;
    }
    let evidence_mismatch = rt.turbo_evidence.is_some()
        && rt
            .fresh_mass(now)
            .is_none_or(|m| !inventory_matches(state, &rt, m));
    if pressure.is_some() && limit.is_ok() && !evidence_mismatch {
        return false;
    }
    rt.turbo_evidence = None;
    if !crate::runtime_mode::is_hitl()
        && rt
            .operational
            .saved
            .qualification
            .completed(Milestone::FillTarget)
    {
        let generation = rt.operational.saved.qualification.generation();
        let _ = rt.operational.saved.qualification.begin_fill(generation);
        let _ = rt.operational.persist();
    }
    rt.engine.status.message="Turbocharge pressure/inventory evidence unavailable or changed; holding closed, requalification required".into();
    if rt.engine.status.phase == Phase::PauseSetup {
        return false;
    }
    if rt
        .valves
        .iter()
        .all(|v| v.is_some_and(|v| !v.open && v.at_ms <= now && now - v.at_ms <= 2000))
    {
        return true;
    }
    rt.engine.status.phase = Phase::Filling;
    let input = rt.input(true, true);
    let effects = rt
        .engine
        .request(Action::PauseFill, input)
        .unwrap_or_default();
    if !crate::runtime_mode::is_hitl() {
        rt.operational.running = true;
        rt.operational.run_generation = rt.operational.saved.qualification.generation();
        rt.operational.target_reached = None;
    }
    drop(rt);
    apply(state, effects);
    true
}
pub(super) fn accepts_mass(state: &AppState, rt: &Runtime, mass: Sample) -> bool {
    mass_binding_current(state, rt)
        && rt.valve_pressure.is_some_and(|p| {
            p.at_ms <= rt.now()
                && rt.now() - p.at_ms <= 2000
                && p.value
                    >= state.fill_targets_snapshot().nitrous.target_pressure_psi
                        - rt.engine.config.turbocharge_pressure_deadband_psi
        })
        && rt.valves.iter().all(|v| {
            v.is_some_and(|v| !v.open && v.at_ms <= rt.now() && rt.now() - v.at_ms <= 2000)
        })
        && rt.turbo_evidence.as_ref().is_some_and(|e| {
            e.accepts_mass(
                context(state, rt),
                mass,
                rt.now(),
                rt.engine.config.fill_tolerance_kg,
            )
        })
}
pub(crate) fn mass_ingress_snapshot(rt: &Runtime) -> serde_json::Value {
    serde_json::json!({"kg":rt.mass.map(|m|m.value),"source":"DAQ selected loadcell","source_timestamp_ms":rt.last_mass_source_ms.map(|s|s.ms),"age_ms":rt.mass.and_then(|m|rt.now().checked_sub(m.at_ms)),"calibration_bound":rt.mass_calibration.is_some()})
}
pub(super) fn decorate_status(state: &AppState, response: &mut serde_json::Value) {
    let rt = state.gse.lock().unwrap();
    let now = rt.now();
    response["fill_mass_ingress"] = mass_ingress_snapshot(&rt);
    response["pressure_psi"] = serde_json::json!(
        rt.pressure
            .filter(|p| p.at_ms <= now && now - p.at_ms <= 2000)
            .map(|p| p.value)
    );
    response["control_pressure_source"] = serde_json::json!(if rt.turbo_inventory_pending
        && matches!(
            rt.engine.status.phase,
            Phase::Turbocharge | Phase::PauseSetup | Phase::Paused
        ) {
        "VB/OX_TANK_PRESSURE/firmware_psi"
    } else {
        "GS calibrated IADC"
    });
    response["turbocharge_evidence_valid"] = serde_json::json!(
        rt.fresh_mass(now)
            .is_some_and(|mass| accepts_mass(state, &rt, mass))
    );
    response["valve_pressure"]=rt.valve_pressure.map_or(serde_json::Value::Null,|p|serde_json::json!({"psi":p.value,"source":"VB/OX_TANK_PRESSURE","source_timestamp_ms":rt.last_valve_pressure_source_ms.map(|s|s.ms),"age_ms":now.checked_sub(p.at_ms)}));
    response["turbocharge"] = serde_json::json!({"active":rt.turbocharge.is_some(),"pending_inventory_qualification":rt.turbo_inventory_pending,"phase":rt.turbocharge.as_ref().map(Controller::phase),"evidence":rt.turbo_evidence,"max_added_nitrogen_mass_kg":rt.engine.config.turbocharge_max_added_mass_kg,"disabled_reason":configuration_reason(&rt)});
}

#[cfg(test)]
mod tests;
