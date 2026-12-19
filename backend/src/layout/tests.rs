use super::*;

/// A custom layout saved before the ox tank PT rename names
/// FUEL_TANK_PRESSURE; it loads with OX_TANK_PRESSURE and the new label,
/// and the shipped layouts no longer name the legacy type.
#[test]
fn legacy_fuel_tank_pressure_layout_loads_as_ox_tank_pressure() {
    let shipped = [
        include_str!("../../layout/layout.json"),
        include_str!("../../layout/layout_hitl.json"),
        include_str!("../../layout/layout_test_fire.json"),
    ];
    for source in shipped {
        assert!(!source.contains("FUEL_TANK_PRESSURE") && !source.contains("Fuel Tank"));
        assert!(source.contains("\"OX_TANK_PRESSURE\""));
    }
    let legacy = shipped[0]
        .replace("OX_TANK_PRESSURE", "FUEL_TANK_PRESSURE")
        .replace("\"Ox Tank Pressure\"", "\"Fuel Tank Pressure\"");
    let path =
        std::env::temp_dir().join(format!("gs-legacy-ox-layout-{}.json", std::process::id()));
    std::fs::write(&path, &legacy).unwrap();
    let loaded = load_layout_file(&path, crate::station_mode::Mode::Normal);
    let _ = std::fs::remove_file(&path);
    let loaded = loaded.unwrap();
    let expected = load_layout_file(
        &default_layout_path(crate::station_mode::Mode::Normal),
        crate::station_mode::Mode::Normal,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&loaded).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let tab = loaded
        .data_tab
        .tabs
        .iter()
        .find(|t| t.id == "OX_TANK_PRESSURE")
        .unwrap();
    assert_eq!(tab.label, "Ox Tank Pressure");

    let mut view = serde_json::json!({"FUEL_TANK_PRESSURE": {"index": 0},
        "items": [{"data_type": "FUEL_TANK_PRESSURE", "label": "Fuel tank pressure"}],
        "note": "FUEL_TANK_PRESSURE is not renamed inside longer text"});
    assert!(canonicalize_legacy_type_names(&mut view));
    assert_eq!(view["OX_TANK_PRESSURE"]["index"], 0);
    assert_eq!(view["items"][0]["data_type"], "OX_TANK_PRESSURE");
    assert_eq!(view["items"][0]["label"], "Ox tank pressure");
    assert_eq!(
        view["note"],
        "FUEL_TANK_PRESSURE is not renamed inside longer text"
    );
    assert!(!canonicalize_legacy_type_names(&mut view));
}

#[test]
fn legacy_layout_phase_groups_keep_their_wire_meaning() {
    let mut value: serde_json::Value =
        serde_json::from_str(include_str!("../../layout/layout.json")).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .remove("flight_phase_version");
    value["state_tab"]["states"][0]["states"] = serde_json::json!(["ParachuteDeploy", "Descent"]);
    let mut layout: LayoutConfig = serde_json::from_value(value).unwrap();
    let original_data = serde_json::to_value(&layout.data_tab).unwrap();
    normalize_flight_phases(&mut layout).unwrap();
    assert_eq!(layout.state_tab.states[0].states, ["Descent", "Reefing"]);
    assert_eq!(layout.flight_phase_version, 1);
    assert_eq!(
        serde_json::to_value(&layout.data_tab).unwrap(),
        original_data
    );
    normalize_flight_phases(&mut layout).unwrap();
    assert_eq!(layout.state_tab.states[0].states, ["Descent", "Reefing"]);
}

#[test]
fn gse_commands_are_available_in_all_layouts_and_prelaunch_valve_widgets() {
    for source in [
        include_str!("../../layout/layout.json"),
        include_str!("../../layout/layout_hitl.json"),
        include_str!("../../layout/layout_test_fire.json"),
    ] {
        let mut layout: LayoutConfig = serde_json::from_str(source).unwrap();
        ensure_gse_sequence_actions(&mut layout);
        let once = serde_json::to_value(&layout).unwrap();
        ensure_gse_sequence_actions(&mut layout);
        assert_eq!(once, serde_json::to_value(&layout).unwrap());
        for (cmd, _) in GSE_SEQUENCE_ACTIONS {
            assert_eq!(
                layout
                    .actions_tab
                    .actions
                    .iter()
                    .filter(|a| a.cmd == cmd)
                    .count(),
                1
            );
        }
        let mut checked = 0;
        for state in &layout.state_tab.states {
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
            for widget in state.sections.iter().flat_map(|s| &s.widgets) {
                if let Some(actions) = &widget.actions
                    && actions.iter().any(|s| s == "Nitrous")
                {
                    checked += 1;
                    for (cmd, _) in GSE_SEQUENCE_ACTIONS {
                        assert!(actions.iter().any(|s| s == cmd));
                    }
                }
            }
        }
        assert!(checked > 0);
    }
}

#[test]
fn each_mode_serves_its_live_diagram_view() {
    use crate::station_mode::Mode;
    let shipped = crate::diagrams::load(&crate::diagrams::diagrams_dir());
    let ids: Vec<&str> = shipped
        .diagrams
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    for (mode, view) in [
        (Mode::Normal, "flight"),
        (Mode::Hitl, "flight"),
        (Mode::Testing, "flight"),
        (Mode::TestFire, "test_fire"),
        (Mode::IntegratedGroundTest, "ground_test"),
    ] {
        let layout = load_layout_file(&default_layout_path(mode), mode).unwrap();
        assert_eq!(layout.live_diagram.as_deref(), Some(view), "{mode:?}");
        assert_eq!(
            crate::diagrams::default_view(mode),
            view,
            "{mode:?}: the files agree with the built-in default"
        );
        assert!(ids.contains(&view), "{view} is served");
        let served = serde_json::to_value(&layout).unwrap();
        assert_eq!(served["live_diagram"], view);
    }
    // A layout without the map (a custom or older file) still gets one.
    let mut layout: LayoutConfig =
        serde_json::from_str(include_str!("../../layout/layout_test_fire.json")).unwrap();
    layout.live_diagrams.clear();
    assert_eq!(live_diagram_for(&layout, Mode::TestFire), "test_fire");
    layout
        .live_diagrams
        .insert("test_fire".into(), "network".into());
    assert_eq!(
        live_diagram_for(&layout, Mode::TestFire),
        "network",
        "the layout chooses"
    );
}

#[test]
fn layout_json_is_valid() {
    let layout = load_layout().expect("layout should parse");
    assert!(layout.version >= 1);
    assert!(!layout.connection_tab.sections.is_empty());
    assert!(!layout.actions_tab.actions.is_empty());
    assert!(!layout.data_tab.tabs.is_empty());
    assert!(!layout.state_tab.states.is_empty());
}

#[test]
fn fc_operator_controls_per_mode_with_kalman_confirmations() {
    use crate::station_mode::Mode;
    for mode in [
        Mode::Normal,
        Mode::Testing,
        Mode::IntegratedGroundTest,
        Mode::Hitl,
        Mode::TestFire,
    ] {
        let layout = load_layout_file(&default_layout_path(mode), mode).unwrap();
        let action = |cmd: &str| {
            layout
                .actions_tab
                .actions
                .iter()
                .find(|a| a.cmd == cmd)
                .cloned()
        };
        let fc = mode != Mode::TestFire;
        for cmd in [
            "ReinitSensors",
            "ReinitBarometer",
            "ReinitIMU",
            "DisableIMU",
            "KalmanStop",
            "KalmanReset",
            "FcSdRetry",
        ] {
            assert_eq!(action(cmd).is_some(), fc, "{mode:?} {cmd}");
        }
        assert_eq!(
            action("KalmanStart").is_some(),
            mode == Mode::Hitl,
            "{mode:?} KalmanStart"
        );
        // Deploy drogue / main stay HITL only.
        assert_eq!(
            action("DeployParachute").is_some(),
            mode == Mode::Hitl,
            "{mode:?} DeployParachute"
        );
        if fc {
            for cmd in ["KalmanStop", "KalmanReset"] {
                let confirm = action(cmd)
                    .unwrap()
                    .confirm
                    .expect("Kalman stop/reset ask first");
                assert!(
                    !confirm.title.is_empty() && !confirm.button.is_empty(),
                    "{cmd}"
                );
            }
            assert!(action("ReinitSensors").unwrap().confirm.is_none());
            assert_eq!(action("KalmanStop").unwrap().label, "Kalman: stop");
        }
    }
    let hitl = load_layout_file(&default_layout_path(Mode::Hitl), Mode::Hitl).unwrap();
    let start = hitl
        .actions_tab
        .actions
        .iter()
        .find(|a| a.cmd == "KalmanStart")
        .unwrap();
    assert_eq!(start.label, "Kalman: start (HITL)");
    assert!(start.confirm.is_none());
}

#[test]
fn every_control_in_every_mode_has_exactly_one_section() {
    use crate::sequences::{ControlSection, control_section};
    use crate::station_mode::Mode;
    let mut names: Vec<&str> = crate::sequences::every_mode_catalog().concat();
    for mode in [
        Mode::Normal,
        Mode::Hitl,
        Mode::TestFire,
        Mode::Testing,
        Mode::IntegratedGroundTest,
    ] {
        names.extend(crate::types::client_command_names(mode));
    }
    names.extend(GSE_SEQUENCE_ACTIONS.iter().map(|(cmd, _)| *cmd));
    names.extend([
        "ResetSim",
        "AutoColdFlow",
        "ResetFlightState",
        "ResetTClock",
        "RecoverStation",
        "RadioRejectTest",
    ]);
    // The colour roles the UI's shared table (`watch/action-roles.json`) defines.
    const ROLES: [&str; 14] = [
        "danger",
        "valve_dump",
        "valve_vent",
        "valve_pilot",
        "valve_nitrogen",
        "valve_nitrous",
        "fill_lines",
        "fill_sequence",
        "ignition",
        "fc",
        "av_bay",
        "recovery",
        "testing",
        "neutral",
    ];
    for name in &names {
        assert!(
            control_section(name).is_some(),
            "{name} has no Actions-tab section"
        );
        let role = crate::sequences::control_role(name);
        assert!(
            role.is_some_and(|role| ROLES.contains(&role)),
            "{name} has no known colour role: {role:?}"
        );
    }
    // Only Abort is danger-tinted; each valve has its own role.
    assert_eq!(
        names
            .iter()
            .filter(|n| crate::sequences::control_role(n) == Some("danger"))
            .count(),
        names.iter().filter(|n| **n == "Abort").count()
    );
    let valves = [
        "Dump",
        "NormallyOpen",
        "Pilot",
        "Nitrogen",
        "Nitrous",
        "RetractPlumbing",
    ];
    let valve_roles: std::collections::BTreeSet<_> = valves
        .iter()
        .map(|v| crate::sequences::control_role(v))
        .collect();
    assert_eq!(valve_roles.len(), valves.len());
    assert_eq!(crate::sequences::control_role("NotACommand"), None);
    assert_eq!(control_section("Abort"), Some(ControlSection::Safety));
    assert_eq!(control_section("NotACommand"), None);
    // Only Abort is a Safety control.
    assert_eq!(
        names
            .iter()
            .filter(|n| control_section(n) == Some(ControlSection::Safety))
            .count(),
        names.iter().filter(|n| **n == "Abort").count()
    );
    // The served layout of every mode assigns each action its section.
    for mode in [
        Mode::Normal,
        Mode::Hitl,
        Mode::TestFire,
        Mode::Testing,
        Mode::IntegratedGroundTest,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let layout = load_layout().expect("layout should parse");
        for action in &layout.actions_tab.actions {
            assert_eq!(
                action.section,
                control_section(&action.cmd),
                "{mode:?} {}",
                action.cmd
            );
            assert!(
                action.section.is_some(),
                "{mode:?} {} has no section",
                action.cmd
            );
            assert_eq!(
                action.role.as_deref(),
                crate::sequences::control_role(&action.cmd),
                "{mode:?} {}",
                action.cmd
            );
        }
        let wire = serde_json::to_value(&layout.actions_tab).unwrap();
        assert!(
            wire["actions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["section"].is_string() && a["role"].is_string())
        );
    }
}

#[test]
fn testing_layout_includes_reset_sim_action() {
    crate::mode_suite!(Testing);
    let layout = load_layout().expect("layout should parse");
    assert!(
        layout
            .actions_tab
            .actions
            .iter()
            .any(|action| action.cmd == "ResetSim")
    );
}

/// Every shipped layout puts the HTFP live ingest status card on its HTFP
/// load-cell subtab, and a subtab only names a live ingest the station serves.
#[test]
fn the_htfp_subtab_shows_the_live_ingest_status() {
    for source in [
        include_str!("../../layout/layout.json"),
        include_str!("../../layout/layout_hitl.json"),
        include_str!("../../layout/layout_test_fire.json"),
    ] {
        let layout: LayoutConfig = serde_json::from_str(source).unwrap();
        let subtabs: Vec<&DataSubtabSpec> = layout
            .data_tab
            .tabs
            .iter()
            .flat_map(|tab| tab.subtabs.iter().flatten())
            .collect();
        let htfp = subtabs
            .iter()
            .find(|s| s.id == "loadcell_htfp")
            .expect("HTFP subtab");
        assert_eq!(
            htfp.live_ingest_status.as_deref(),
            Some(crate::htfp_live::SOURCE)
        );
        for subtab in subtabs {
            if let Some(board) = &subtab.live_ingest_status {
                assert_eq!(board, crate::htfp_live::SOURCE, "{}", subtab.id);
            }
        }
    }
}

/// SOP REV A calls it Supercharge. The command id stays `Turbocharge`; every
/// label an operator sees says Supercharge, also in a layout saved with the
/// old built-in label. A label a person typed is kept.
#[test]
fn the_turbocharge_command_is_labelled_supercharge() {
    let label = |layout: &LayoutConfig| {
        layout
            .actions_tab
            .actions
            .iter()
            .find(|a| a.cmd == "Turbocharge")
            .map(|a| a.label.clone())
    };
    let mut layout: LayoutConfig =
        serde_json::from_str(include_str!("../../layout/layout_test_fire.json")).unwrap();
    ensure_gse_sequence_actions(&mut layout);
    assert_eq!(label(&layout).as_deref(), Some("Supercharge"));
    for spec in &mut layout.actions_tab.actions {
        if spec.cmd == "Turbocharge" {
            spec.label = "Turbocharge".into();
        }
    }
    ensure_gse_sequence_actions(&mut layout);
    assert_eq!(label(&layout).as_deref(), Some("Supercharge"));
    for spec in &mut layout.actions_tab.actions {
        if spec.cmd == "Turbocharge" {
            spec.label = "N2 top-up".into();
        }
    }
    ensure_gse_sequence_actions(&mut layout);
    assert_eq!(label(&layout).as_deref(), Some("N2 top-up"));
    assert_eq!(
        crate::recording_store::EventKind::Turbocharge.title(),
        "Supercharge"
    );
    assert_eq!(
        crate::recording_store::EventKind::Turbocharge.id(),
        "turbocharge"
    );
}
