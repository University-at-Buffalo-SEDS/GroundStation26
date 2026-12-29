//! Normalizing layouts and runtime overrides.

use super::*;

/// BAROMETER_DATA is (altitude, pressure, temperature) in every recording:
/// the FC always sent that order, and only the station's labels were wrong
/// before the fix. A layout saved before it (inside an SD import manifest or
/// a portable replay) labels the channels (pressure, temperature, altitude);
/// this puts every BAROMETER_DATA label back on the value it names. Returns
/// whether anything changed.
pub(crate) fn relabel_legacy_barometer(layout: &mut serde_json::Value) -> bool {
    fn index_for(label: &str) -> Option<u64> {
        let l = label.to_ascii_lowercase();
        if l.contains("alt") || l == "barometer" {
            Some(0)
        } else if l.contains("press") || l.contains("prs") {
            Some(1)
        } else if l.contains("temp") || l.contains("tmp") {
            Some(2)
        } else {
            None
        }
    }
    fn walk(v: &mut serde_json::Value, changed: &mut bool) {
        match v {
            serde_json::Value::Object(map) => {
                let baro = |map: &serde_json::Map<String, serde_json::Value>, key: &str| {
                    map.get(key).and_then(|v| v.as_str()) == Some("BAROMETER_DATA")
                };
                if baro(map, "id")
                    && let Some(channels) = map.get_mut("channels").and_then(|c| c.as_array_mut())
                    && channels.len() == 3
                {
                    let labels: Vec<String> = channels
                        .iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect();
                    let mut ordered: Vec<Option<String>> = vec![None, None, None];
                    for label in &labels {
                        if let Some(i) = index_for(label) {
                            ordered[i as usize] = Some(label.clone());
                        }
                    }
                    if ordered.iter().all(Option::is_some)
                        && ordered.iter().flatten().ne(labels.iter())
                    {
                        *channels = ordered
                            .into_iter()
                            .flatten()
                            .map(serde_json::Value::from)
                            .collect();
                        *changed = true;
                    }
                }
                if baro(map, "data_type") {
                    if let Some(items) = map.get_mut("items").and_then(|c| c.as_array_mut()) {
                        for item in items {
                            let want = item["label"].as_str().and_then(index_for);
                            if let Some(want) = want
                                && item["index"].as_u64() != Some(want)
                            {
                                item["index"] = want.into();
                                *changed = true;
                            }
                        }
                    }
                    let want = map
                        .get("label")
                        .and_then(|l| l.as_str())
                        .and_then(index_for);
                    if let Some(want) = want
                        && map
                            .get("index")
                            .and_then(|i| i.as_u64())
                            .is_some_and(|i| i != want)
                    {
                        map.insert("index".into(), want.into());
                        *changed = true;
                    }
                }
                map.values_mut().for_each(|v| walk(v, changed));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, changed)),
            _ => {}
        }
    }
    let mut changed = false;
    walk(layout, &mut changed);
    changed
}
/// Every action carries the section its command belongs to, from the one
/// backend table beside the per-mode command catalogs, and that section's
/// operator label, and its colour role.
pub(super) fn assign_control_sections(layout: &mut LayoutConfig) {
    for action in &mut layout.actions_tab.actions {
        action.section = crate::sequences::control_section(&action.cmd);
        action.section_label = action.section.map(|s| s.label().to_string());
        action.role = crate::sequences::control_role(&action.cmd).map(str::to_string);
        action.confirm = crate::fc_kalman::confirmation(&action.cmd)
            .or_else(|| crate::gse::fill_dump::confirmation(&action.cmd));
    }
}
pub(super) fn normalize_flight_phases(layout: &mut LayoutConfig) -> Result<(), String> {
    let version = layout.flight_phase_version;
    if version > crate::types::FLIGHT_PHASE_VERSION {
        return Err("Unsupported flight phase version".into());
    }
    for group in &mut layout.state_tab.states {
        for phase in &mut group.states {
            *phase = crate::types::canonical_phase_key(phase, version).to_owned();
        }
    }
    layout.flight_phase_version = crate::types::FLIGHT_PHASE_VERSION;
    Ok(())
}
/// The dashboard's launch capture window for `mode`, in ms: a test fire's
/// burn fits in 30 s, a flight is kept for 10 min.
pub(crate) fn launch_capture_window_ms(mode: crate::station_mode::Mode) -> u32 {
    if mode == crate::station_mode::Mode::TestFire {
        30_000
    } else {
        600_000
    }
}
pub(super) fn apply_runtime_layout_overrides(
    layout: &mut LayoutConfig,
    mode: crate::station_mode::Mode,
) {
    layout.test_fire_mode = mode == crate::station_mode::Mode::TestFire;
    layout.launch_capture_window_ms = Some(launch_capture_window_ms(mode));
    layout.igt_mode = mode == crate::station_mode::Mode::IntegratedGroundTest;
    layout.live_diagram = Some(live_diagram_for(layout, mode));
    if crate::rrls::is_rrls() {
        layout.branding.app_name = Some("RRLS".into());
        layout.branding.dashboard_title = Some("RRLS".into());
    }
    ensure_gse_sequence_actions(layout);
    if crate::gse::fill_dump::mode_allows(mode) && !crate::rrls::is_rrls() {
        ensure_fill_dump_actions(layout);
    }
    for (cmd, label) in [
        ("ToggleAvBayUnderglow", "AV Bay Underglow"),
        ("ToggleFlightBuzzer", "Flight Buzzer"),
        ("ResetTClock", "Reset T-clock"),
        ("ResetFlightState", "Reset flight state to Idle"),
        ("RecoverStation", "Recover station"),
    ] {
        if cmd == "ResetFlightState" && mode != crate::station_mode::Mode::Hitl {
            continue;
        }
        if !layout
            .actions_tab
            .actions
            .iter()
            .any(|action| action.cmd == cmd)
        {
            layout.actions_tab.actions.push(
                serde_json::from_value(serde_json::json!({
                    "cmd": cmd, "label": label, "group": "Operator recovery",
                    "border": "#f59e0b", "bg": "#451a03", "fg": "#fef3c7"
                }))
                .expect("valid operator recovery action"),
            );
        }
    }
    // HITL lists the Ground test controls too; they are refused (and the
    // client hides them) unless the HITL replay is on (IgtStatus.igt_active).
    if matches!(
        mode,
        crate::station_mode::Mode::IntegratedGroundTest | crate::station_mode::Mode::Hitl
    ) {
        ensure_igt_actions(layout);
    }
    if mode == crate::station_mode::Mode::IntegratedGroundTest {
        ensure_igt_thrust_action(layout);
    }
    // The FC sensor, Kalman and SD controls wherever the FC is present
    // (every mode but test fire); Kalman: start in HITL only.
    if mode != crate::station_mode::Mode::TestFire {
        ensure_fc_operator_actions(layout, mode == crate::station_mode::Mode::Hitl);
        ensure_fc_sd_retry_action(layout);
    }
    // Radio test mode (radio_reject_test): an HTTP action on the primary,
    // listed under Testing in every mode.
    if !crate::rrls::is_rrls()
        && !layout
            .actions_tab
            .actions
            .iter()
            .any(|action| action.cmd == crate::radio_reject_test::COMMAND)
    {
        layout.actions_tab.actions.push(
            serde_json::from_value(serde_json::json!({
                "cmd": crate::radio_reject_test::COMMAND, "label": "Radio test: reject AV-bay link",
                "group": "Radio test", "border": "#ef4444", "bg": "#450a0a", "fg": "#fee2e2"
            }))
            .expect("valid radio test action"),
        );
    }
    if mode != crate::station_mode::Mode::Testing {
        return;
    }
    if layout
        .actions_tab
        .actions
        .iter()
        .any(|action| action.cmd == "ResetSim")
    {
        return;
    }
    layout.actions_tab.actions.insert(
        0,
        ActionSpec {
            group: "Recording".into(),
            label: "Reset Sim".to_string(),
            cmd: "ResetSim".to_string(),
            border: "#38bdf8".to_string(),
            bg: "#082f49".to_string(),
            fg: "#e0f2fe".to_string(),
            illuminated: false,
            spacer_before: false,
            spacer_after: false,
            new_row_before: false,
            new_row_after: true,
            spacer_row_before: false,
            spacer_row_after: true,
            section: None,
            section_label: None,
            role: None,
            confirm: None,
        },
    );
}
/// The live-diagram view a layout names for `mode`, else the built-in one.
pub(crate) fn live_diagram_for(layout: &LayoutConfig, mode: crate::station_mode::Mode) -> String {
    let key = serde_json::to_value(mode)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    layout
        .live_diagrams
        .get(&key)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map_or_else(
            || crate::diagrams::default_view(mode).to_string(),
            str::to_owned,
        )
}
/// The integrated ground test uses the flight layout (AV bay, FC, recovery
/// and fill content) with the Ground test controls added first.
pub(super) fn ensure_igt_actions(layout: &mut LayoutConfig) {
    // Retired: a ground test always fires its pyros (no LIVE PYRO/Dry-run).
    layout
        .actions_tab
        .actions
        .retain(|action| !RETIRED_IGT_ACTIONS.contains(&action.cmd.as_str()));
    for (index, (cmd, label)) in IGT_ACTIONS.into_iter().enumerate() {
        if layout
            .actions_tab
            .actions
            .iter()
            .any(|action| action.cmd == cmd)
        {
            continue;
        }
        let (border, bg, fg) = ("#f97316", "#431407", "#ffedd5");
        layout.actions_tab.actions.insert(
            index,
            serde_json::from_value(serde_json::json!({
                "cmd": cmd, "label": label, "group": "Ground test",
                "border": border, "bg": bg, "fg": fg, "illuminated": true
            }))
            .expect("valid ground test action"),
        );
    }
}
/// The thrust source's entry (integrated ground test only), after the other
/// Ground test controls.
pub(super) fn ensure_igt_thrust_action(layout: &mut LayoutConfig) {
    if layout
        .actions_tab
        .actions
        .iter()
        .any(|a| a.cmd == "IgtThrust")
    {
        return;
    }
    let index = layout
        .actions_tab
        .actions
        .iter()
        .position(|a| a.cmd == "IgtExit")
        .map_or(0, |i| i + 1);
    layout.actions_tab.actions.insert(
        index,
        serde_json::from_value(serde_json::json!({
            "cmd": "IgtThrust", "label": "Enter ground test (thrust)", "group": "Ground test",
            "border": "#f97316", "bg": "#431407", "fg": "#ffedd5", "illuminated": true
        }))
        .expect("valid ground test action"),
    );
}
/// The FC operator controls every mode with an FC offers (labels as the
/// HITL layout names them), appended after the last Flight computer action.
pub(super) const FC_OPERATOR_ACTIONS: [(&str, &str); 6] = [
    ("ReinitSensors", "Reinit Sensors"),
    ("ReinitBarometer", "Reinit Barometer"),
    ("ReinitIMU", "Reinit IMU"),
    ("DisableIMU", "Disable IMU"),
    (crate::fc_kalman::STOP, "Kalman: stop"),
    (crate::fc_kalman::RESET, "Kalman: reset"),
];
pub(super) fn ensure_fc_operator_actions(layout: &mut LayoutConfig, hitl: bool) {
    let start = [(crate::fc_kalman::START, "Kalman: start (HITL)")];
    let wanted = FC_OPERATOR_ACTIONS
        .iter()
        .chain(if hitl { start.iter() } else { [].iter() });
    for (cmd, label) in wanted {
        let actions = &mut layout.actions_tab.actions;
        if actions.iter().any(|action| action.cmd == *cmd) {
            continue;
        }
        let last_fc = actions.iter().rposition(|action| {
            crate::sequences::control_section(&action.cmd)
                == Some(crate::sequences::ControlSection::FlightComputer)
        });
        let (index, group) = match last_fc {
            Some(index) => (index + 1, actions[index].group.clone()),
            None => (actions.len(), "Flight controls".to_string()),
        };
        actions.insert(
            index,
            serde_json::from_value(serde_json::json!({
                "cmd": cmd, "label": label, "group": group,
                "border": "#38bdf8", "bg": "#0b1220", "fg": "#e0f2fe"
            }))
            .expect("valid FC operator action"),
        );
    }
}
/// `FcSdRetry` after the last Flight computer action, in its group.
pub(super) fn ensure_fc_sd_retry_action(layout: &mut LayoutConfig) {
    let actions = &mut layout.actions_tab.actions;
    if actions.iter().any(|action| action.cmd == "FcSdRetry") {
        return;
    }
    let last_fc = actions.iter().rposition(|action| {
        crate::sequences::control_section(&action.cmd)
            == Some(crate::sequences::ControlSection::FlightComputer)
    });
    let (index, group) = match last_fc {
        Some(index) => (index + 1, actions[index].group.clone()),
        None => (actions.len(), "Flight controls".to_string()),
    };
    actions.insert(
        index,
        serde_json::from_value(serde_json::json!({
            "cmd": "FcSdRetry", "label": "Retry FC SD", "group": group,
            "border": "#38bdf8", "bg": "#082f49", "fg": "#e0f2fe"
        }))
        .expect("valid FC SD retry action"),
    );
}
pub(super) const IGT_ACTIONS: [(&str, &str); 2] = [
    ("IgtEnter", "Enter ground test"),
    ("IgtExit", "Exit ground test"),
];
pub(super) const RETIRED_IGT_ACTIONS: [&str; 2] = ["IgtLivePyro", "IgtDryRun"];
pub(super) const GSE_SEQUENCE_ACTIONS: [(&str, &str); 6] = [
    ("StartFill", "Start fill"),
    ("PauseFill", "Pause fill"),
    ("CancelFill", "Cancel fill"),
    ("NitrogenTest", "Nitrogen test"),
    ("Turbocharge", "Supercharge"),
    ("ValveSelfTest", "Valve self-test"),
];
/// Built-in labels since renamed: a saved layout still showing one gets the
/// current label. A label a person typed is kept. Turbocharge is Supercharge
/// in the SOP (REV A); the command id stays `Turbocharge`.
pub(super) const RETIRED_GSE_ACTION_LABELS: [(&str, &str); 1] = [("Turbocharge", "Turbocharge")];
pub(super) const FILL_DUMP_ACTIONS: [(&str, &str); 3] = [
    ("StartFillDumpTest", "Fill and dump test"),
    ("OpenDumpForTest", "Open Dump and Vent"),
    ("EndFillDumpTest", "End fill and dump test"),
];
/// The full fill and dump test's controls, after the GSE sequence actions
/// (test fire, testing and HITL only).
pub(super) fn ensure_fill_dump_actions(layout: &mut LayoutConfig) {
    let actions = &mut layout.actions_tab.actions;
    let mut index = actions
        .iter()
        .rposition(|a| a.group == "GSE sequence actions")
        .map_or(0, |i| i + 1);
    for (cmd, label) in FILL_DUMP_ACTIONS {
        if actions.iter().any(|a| a.cmd == cmd) {
            continue;
        }
        actions.insert(
            index,
            serde_json::from_value::<ActionSpec>(serde_json::json!({
                "cmd": cmd, "label": label, "group": "GSE sequence actions",
                "border": "#38bdf8", "bg": "#082f49", "fg": "#e0f2fe"
            }))
            .expect("valid fill and dump test action"),
        );
        index += 1;
    }
}
pub(super) fn is_ground_action_state(state: &str) -> bool {
    matches!(
        state,
        "Startup" | "Idle" | "PreFill" | "FillTest" | "NitrogenFill" | "NitrousFill" | "Armed"
    )
}
/// All clients (including embedded state widgets) resolve commands from this
/// catalog. Frontend-only injection into ActionsTab leaves those widgets empty.
pub(super) fn ensure_gse_sequence_actions(layout: &mut LayoutConfig) {
    let mut sequence = Vec::new();
    for (cmd, label) in GSE_SEQUENCE_ACTIONS {
        let mut spec =
            if let Some(index) = layout.actions_tab.actions.iter().position(|a| a.cmd == cmd) {
                layout.actions_tab.actions.remove(index)
            } else {
                serde_json::from_value::<ActionSpec>(serde_json::json!({
                    "cmd": cmd, "label": label, "border": "#38bdf8",
                    "bg": "#082f49", "fg": "#e0f2fe", "illuminated": true
                }))
                .expect("valid built-in GSE action")
            };
        if RETIRED_GSE_ACTION_LABELS.contains(&(cmd, spec.label.as_str())) {
            spec.label = label.into();
        }
        spec.group = "GSE sequence actions".into();
        sequence.push(spec);
    }
    sequence.append(&mut layout.actions_tab.actions);
    layout.actions_tab.actions = sequence;
    // Stock layouts share sections between filling and Aborted. Split those
    // selections so adding prelaunch commands does not alter abort/flight views.
    let mut ground_layouts = Vec::new();
    for state in &mut layout.state_tab.states {
        if state.states.iter().any(|s| is_ground_action_state(s))
            && !state.states.iter().all(|s| is_ground_action_state(s))
        {
            let mut ground = state.clone();
            ground.states.retain(|s| is_ground_action_state(s));
            state.states.retain(|s| !is_ground_action_state(s));
            ground_layouts.push(ground);
        }
    }
    layout.state_tab.states.extend(ground_layouts);
    for state in &mut layout.state_tab.states {
        // Do not introduce ground commands into flight/recovery views.
        if !state.states.iter().all(|s| {
            matches!(
                s.as_str(),
                "Startup"
                    | "Idle"
                    | "PreFill"
                    | "FillTest"
                    | "NitrogenFill"
                    | "NitrousFill"
                    | "Armed"
            )
        }) {
            continue;
        }
        for section in &mut state.sections {
            for widget in &mut section.widgets {
                let Some(actions) = widget.actions.as_mut() else {
                    continue;
                };
                if !actions.iter().any(|cmd| {
                    matches!(
                        cmd.as_str(),
                        "Dump" | "NormallyOpen" | "Pilot" | "Nitrogen" | "Nitrous" | "StartFill"
                    )
                }) {
                    continue;
                }
                let mut grouped: Vec<String> = GSE_SEQUENCE_ACTIONS
                    .iter()
                    .map(|(cmd, _)| (*cmd).into())
                    .collect();
                grouped.extend(
                    actions
                        .iter()
                        .filter(|cmd| !GSE_SEQUENCE_ACTIONS.iter().any(|(new, _)| new == cmd))
                        .cloned(),
                );
                *actions = grouped;
            }
        }
    }
}
