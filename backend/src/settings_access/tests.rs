use super::*;
use crate::auth::{CalibrationAccess, CommandAccess, Permissions, StreamRole};

fn principal(
    roles: Vec<StreamRole>,
    permissions: Permissions,
    commands: &[&str],
    calibration: CalibrationAccess,
) -> AuthPrincipal {
    AuthPrincipal {
        roles,
        username: Some("someone".into()),
        permissions,
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: CommandAccess {
            allowed_commands: commands.iter().map(|c| c.to_string()).collect(),
        },
        calibration_access: calibration,
    }
}

fn viewer() -> AuthPrincipal {
    principal(
        vec![],
        Permissions {
            view_data: true,
            ..Permissions::default()
        },
        &[],
        CalibrationAccess::default(),
    )
}

fn operator(commands: &[&str]) -> AuthPrincipal {
    principal(
        vec![],
        Permissions {
            view_data: true,
            send_commands: true,
            ..Permissions::default()
        },
        commands,
        CalibrationAccess::default(),
    )
}

fn admin() -> AuthPrincipal {
    principal(
        vec![StreamRole::Admin],
        Permissions {
            view_data: true,
            ..Permissions::default()
        },
        &[],
        CalibrationAccess::default(),
    )
}

fn editable(principal: &AuthPrincipal) -> Vec<String> {
    view(principal)
        .settings
        .into_iter()
        .filter(|s| s.editable)
        .map(|s| s.id)
        .collect()
}

#[test]
fn ids_are_unique_and_sections_are_the_settings_sections() {
    let list = view(&viewer());
    let mut ids: Vec<&str> = list.settings.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    let before = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), before, "duplicate setting id");
    for setting in &list.settings {
        assert!(
            [
                "mission",
                "loadcells",
                "sequences",
                "flight",
                "weather",
                "network",
                "safety",
                "mode",
                "users",
                "pairing",
                "locations",
                "sequence_access",
                "physical_panel",
                "power"
            ]
            .contains(&setting.section.as_str()),
            "{}: unknown section {}",
            setting.id,
            setting.section
        );
        assert!(!setting.requires.is_empty() && setting.requires.iter().all(|a| !a.is_empty()));
    }
    // The station parameters are listed under their own ids and rule.
    let regulator = list
        .settings
        .iter()
        .find(|s| s.id == "parameter:n2o_regulator_set_psi")
        .unwrap();
    assert_eq!(regulator.section, "mission");
    assert_eq!(regulator.requires, vec![vec!["send_commands".to_string()]]);
}

#[test]
fn a_viewer_may_change_only_its_own_devices_participation() {
    assert_eq!(editable(&viewer()), ["proximity_participation"]);
    // An anonymous viewer not even that.
    let anonymous = AuthPrincipal {
        anonymous: true,
        ..viewer()
    };
    assert!(editable(&anonymous).is_empty());
}

#[test]
fn an_operator_gets_what_its_permissions_allow() {
    let ids = editable(&operator(&["Abort", "StationMode"]));
    for id in [
        "fill_targets",
        "fill_source",
        "gse_config",
        "apogee_planner_run",
        "flight_sim",
        "paired_settings",
        "proximity_participation",
        "station_mode",
        "parameter:n2_regulator_set_psi",
        "motor_grain",
        "flightforge_motor",
    ] {
        assert!(ids.contains(&id.to_string()), "{id} missing from {ids:?}");
    }
    for id in [
        "auto_zero",
        "kg50_input",
        "mcp_vref",
        "sensor_calibration",
        "plumbing_drive",
        "apogee_planner_settings",
        "fire_review",
        "delete_saved_data",
        "los_prediction",
        "station_pairing",
        "station_clocks",
        "proximity_settings",
        "firmware_sim",
        "users_and_permissions",
        "station_locations",
        "sequence_access",
        "physical_panel",
        "station_power",
    ] {
        assert!(
            !ids.contains(&id.to_string()),
            "{id} must be hidden: {ids:?}"
        );
    }
    // An empty command list allows every command; a list without the
    // command does not.
    assert!(editable(&operator(&[])).contains(&"plumbing_drive".to_string()));
    assert!(!editable(&operator(&["Abort"])).contains(&"station_mode".to_string()));
    // Calibration edit adds the calibration settings (auto zero also needs
    // command permission).
    let calibrator = AuthPrincipal {
        calibration_access: CalibrationAccess {
            view: true,
            edit: true,
        },
        ..viewer()
    };
    let ids = editable(&calibrator);
    assert!(
        ids.contains(&"kg50_input".to_string()) && ids.contains(&"sensor_calibration".to_string())
    );
    assert!(!ids.contains(&"auto_zero".to_string()));
    assert!(ids.contains(&"paired_settings".to_string()));
}

#[test]
fn an_administrator_may_change_everything() {
    let list = view(&admin());
    assert!(list.settings.iter().all(|s| s.editable));
}
