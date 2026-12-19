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
        "loadcell_oscillation",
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

#[test]
fn every_served_setting_declares_its_confirm_level_and_what_it_affects() {
    let list = view(&admin());
    assert_eq!(list.version, 2);
    assert!(list.settings.iter().any(|s| s.id.starts_with("parameter:")));
    for row in &list.settings {
        let served = serde_json::to_value(row).unwrap();
        assert!(
            matches!(served["confirm"].as_str(), Some("required" | "none")),
            "{} has no confirm level: {served}",
            row.id
        );
        if row.confirm == Confirm::Required {
            assert!(
                !row.affects.trim().is_empty(),
                "{} needs an affects text",
                row.id
            );
        }
    }
    // Every station setting is shared: each one asks for confirmation.
    assert!(list.settings.iter().all(|s| s.confirm == Confirm::Required));
}

fn request(setting: &str) -> ConfirmationRequest {
    ConfirmationRequest {
        setting: setting.into(),
        from: " AMP2 / P8 ".into(),
        to: "P6 differential".into(),
        device: "Rylan's iPad".into(),
    }
}

#[test]
fn a_confirmation_is_recorded_only_for_a_setting_the_account_may_change() {
    use axum::http::StatusCode;
    let calibrator = AuthPrincipal {
        calibration_access: CalibrationAccess {
            view: true,
            edit: true,
        },
        ..viewer()
    };
    assert_eq!(
        confirmation_text(&calibrator, &request("kg50_input")).unwrap(),
        "Setting change confirmed: 50 kg input AMP2 / P8 -> P6 differential by someone on Rylan's iPad."
    );
    assert_eq!(
        confirmation_text(&viewer(), &request("kg50_input"))
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(confirmation_text(&operator(&[]), &request("parameter:n2_regulator_set_psi")).is_ok());
    // An app-local setting the station knows: any signed-in account.
    assert!(confirmation_text(&viewer(), &request("app:account.device_name")).is_ok());
    // Not any `app:` id: only the declared ones.
    for bad in ["", "app:", "app:units", "no_such_setting", &"x".repeat(101)] {
        assert_eq!(
            confirmation_text(&admin(), &request(bad)).unwrap_err().0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    let mut long = request("app:account.device_name");
    long.to = "v".repeat(201);
    assert_eq!(
        confirmation_text(&admin(), &long).unwrap_err().0,
        StatusCode::BAD_REQUEST
    );
    let anonymous = AuthPrincipal {
        anonymous: true,
        ..admin()
    };
    assert_eq!(
        confirmation_text(&anonymous, &request("app:account.device_name"))
            .unwrap_err()
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_confirmed_change_writes_one_station_message_row() {
    use crate::telemetry_db::{DbQueueItem, DbWrite};
    use axum::http::StatusCode;
    let mut state = crate::state::tests::test_app_state().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<DbQueueItem>(8);
    Arc::get_mut(&mut state).unwrap().db_queue_tx = tx;
    let response = record_confirmation(&state, &admin(), &request("mcp_vref"));
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let mut rows = Vec::new();
    while let Ok(item) = rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Message { message, .. }) = item {
            rows.push(message);
        }
    }
    assert_eq!(
        rows,
        [
            "Setting change confirmed: DAQ ADC reference AMP2 / P8 -> P6 differential by someone on Rylan's iPad."
        ]
    );
    let refused = record_confirmation(&state, &viewer(), &request("mcp_vref"));
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(
        rx.try_recv().is_err(),
        "a refused confirmation writes nothing"
    );
}

#[test]
fn a_confirmation_is_one_line_whatever_the_request_holds() {
    let calibrator = AuthPrincipal {
        calibration_access: CalibrationAccess {
            view: true,
            edit: true,
        },
        ..viewer()
    };
    let request = ConfirmationRequest {
        setting: "kg50_input\n".into(),
        from: "AMP2\nSetting change confirmed: forged".into(),
        to: "P6\r\t\u{1b}[2J".into(),
        device: "iPad\u{0}".into(),
    };
    let text = confirmation_text(&calibrator, &request).unwrap();
    assert!(!text.chars().any(char::is_control), "{text:?}");
    assert_eq!(
        text,
        "Setting change confirmed: 50 kg input AMP2 Setting change confirmed: forged -> P6   [2J by someone on iPad."
    );
}

#[test]
fn confirmations_are_limited_per_user_per_minute() {
    let start = std::time::Instant::now();
    let mut recent = std::collections::HashMap::new();
    for _ in 0..10 {
        assert!(throttle_allows(&mut recent, "ana", start));
    }
    assert!(
        !throttle_allows(&mut recent, "ana", start),
        "the 11th in a minute"
    );
    // Another user is not affected.
    assert!(throttle_allows(&mut recent, "ben", start));
    // A minute later the window has moved on.
    let later = start + std::time::Duration::from_secs(60);
    assert!(throttle_allows(&mut recent, "ana", later));
}

#[test]
fn audit_rows_give_way_when_the_database_queue_is_half_full() {
    let (tx, _rx) = tokio::sync::mpsc::channel::<u8>(8);
    assert!(audit_queue_has_room(&tx));
    for _ in 0..4 {
        tx.try_send(0).unwrap();
    }
    // Half of the queue stays for flight state, calibration and the rest.
    assert!(!audit_queue_has_room(&tx));
}

#[test]
fn the_access_list_names_the_audited_app_settings() {
    let list = view(&viewer());
    assert_eq!(list.app_settings, APP_SETTINGS);
    assert!(APP_SETTINGS.iter().all(|id| id.starts_with("app:")));
}
