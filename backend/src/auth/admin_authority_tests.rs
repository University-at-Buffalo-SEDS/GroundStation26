use super::*;

fn user(name: &str, roles: Vec<StreamRole>, permissions: Permissions) -> UserRecord {
    UserRecord {
        roles,
        username: name.into(),
        password: PasswordHashRecord {
            algorithm: default_password_algorithm(),
            iterations: 1,
            salt_b64: String::new(),
            hash_b64: String::new(),
        },
        permissions,
        command_access: CommandAccess {
            allowed_commands: vec!["Pilot".into()],
        },
        calibration_access: CalibrationAccess::default(),
        disabled: false,
    }
}

/// Every stored flag combination an admin record might carry, including
/// none at all and each single flag on its own.
fn stored_variants() -> Vec<Permissions> {
    let mut variants = vec![Permissions::default(), Permissions::all()];
    for permission in Permission::ALL {
        let mut only: serde_json::Value = serde_json::to_value(Permissions::default()).unwrap();
        only[permission.field_name()] = true.into();
        variants.push(serde_json::from_value(only).unwrap());
    }
    variants
}

fn assert_holds_everything(permissions: Permissions, context: &str) {
    assert_eq!(permissions, Permissions::all(), "{context}");
    for permission in Permission::ALL {
        assert!(
            permissions.flag(*permission),
            "{context}: {permission:?} flag"
        );
        assert!(
            permissions.allows(*permission),
            "{context}: {permission:?} allowed"
        );
    }
}

#[test]
fn permission_list_covers_every_serialized_flag() {
    // Fails if a flag is ever added to `Permissions` without also being
    // part of `Permission::ALL` (and therefore `Permissions::all()`).
    let default = serde_json::to_value(Permissions::default()).unwrap();
    let mut stored: Vec<_> = default.as_object().unwrap().keys().cloned().collect();
    let mut listed: Vec<_> = Permission::ALL
        .iter()
        .map(|p| p.field_name().to_string())
        .collect();
    stored.sort();
    listed.sort();
    assert_eq!(stored, listed);
    let all = serde_json::to_value(Permissions::all()).unwrap();
    assert!(
        all.as_object()
            .unwrap()
            .values()
            .all(|v| v == &serde_json::Value::Bool(true))
    );
    assert_eq!(all.as_object().unwrap().len(), Permission::ALL.len());
}

#[test]
fn admin_role_grants_every_permission_whatever_is_stored() {
    for stored in stored_variants() {
        for roles in [
            vec![StreamRole::Admin],
            vec![StreamRole::Admin, StreamRole::StreamViewer],
            vec![
                StreamRole::StreamViewer,
                StreamRole::Admin,
                StreamRole::StreamMaster,
            ],
        ] {
            assert_holds_everything(stored.for_roles(&roles), &format!("{stored:?} {roles:?}"));
        }
    }
}

#[test]
fn non_admin_roles_keep_exactly_their_stored_flags() {
    for stored in stored_variants() {
        for roles in [
            vec![],
            vec![StreamRole::StreamAdmin],
            vec![StreamRole::StreamMaster],
            vec![StreamRole::StreamViewer],
        ] {
            assert_eq!(stored.for_roles(&roles), stored.normalized(), "{roles:?}");
        }
    }
    let viewer = Permissions {
        view_data: true,
        ..Default::default()
    };
    assert!(
        !viewer
            .for_roles(&[StreamRole::StreamAdmin])
            .allows(Permission::VoiceTransmit)
    );
}

fn assert_admin_principal(principal: &AuthPrincipal, context: &str) {
    assert_holds_everything(principal.permissions, context);
    assert!(
        principal.command_access.allowed_commands.is_empty(),
        "{context}"
    );
    for command in [
        "FirmwareUpdate",
        "StreamControl",
        "RetractPlumbing",
        "Abort",
        "ValveSelfTest",
    ] {
        assert!(
            principal.allows_command_name(command),
            "{context}: {command}"
        );
    }
    assert!(
        principal.calibration_access.view && principal.calibration_access.edit,
        "{context}"
    );
    assert!(
        principal.can_manage_stream() && principal.can_publish_camera(),
        "{context}"
    );
    assert!(
        !principal.roles.contains(&StreamRole::StreamViewer),
        "{context}"
    );
    let status = principal.session_status();
    assert_holds_everything(status.permissions, context);
    assert!(
        status.can_view_calibration && status.can_edit_calibration,
        "{context}"
    );
}

fn claims(
    roles: Vec<StreamRole>,
    permissions: Permissions,
    issuer: &str,
) -> crate::station_pairing::Claims {
    crate::station_pairing::Claims {
        installation_id: "test".into(),
        issuer: issuer.into(),
        username: "Chief".into(),
        issued_at_ms: now_ms(),
        expires_at_ms: now_ms() + 60_000,
        nonce: "n".into(),
        roles,
        permissions,
        command_access: CommandAccess {
            allowed_commands: vec!["Pilot".into()],
        },
        calibration_access: CalibrationAccess::default(),
        remembered: false,
    }
}

#[test]
fn paired_admin_holds_every_permission_even_with_stale_claims() {
    for stored in stored_variants() {
        let config = UsersFile {
            users: vec![user(
                "chief",
                vec![StreamRole::Admin, StreamRole::StreamViewer],
                stored,
            )],
            ..Default::default()
        };
        for claimed in stored_variants() {
            for permission in Permission::ALL {
                // Peer-issued portable session: both stations say admin.
                let principal = paired_principal(
                    &config,
                    &claims(vec![StreamRole::Admin], claimed, "primary"),
                    "rrls",
                    *permission,
                    now_ms(),
                )
                .unwrap();
                assert_admin_principal(&principal, "peer-issued");
                // A token this station issued follows the current local role.
                let principal = paired_principal(
                    &config,
                    &claims(vec![], claimed, "rrls"),
                    "rrls",
                    *permission,
                    now_ms(),
                )
                .unwrap();
                assert_admin_principal(&principal, "self-issued");
            }
        }
    }
}

#[test]
fn paired_non_admin_and_unconfirmed_admin_stay_intersected() {
    let operator = Permissions {
        view_data: true,
        send_commands: true,
        ..Default::default()
    };
    let config = UsersFile {
        users: vec![user("chief", vec![StreamRole::Admin], operator)],
        ..Default::default()
    };
    // The peer did not vouch for administrator: no admin authority here.
    let principal = paired_principal(
        &config,
        &claims(vec![], operator, "primary"),
        "rrls",
        Permission::ViewData,
        now_ms(),
    )
    .unwrap();
    assert!(!principal.is_admin());
    assert!(!principal.permissions.voice_transmit);
    assert!(
        paired_principal(
            &config,
            &claims(vec![], operator, "primary"),
            "rrls",
            Permission::VoiceTransmit,
            now_ms()
        )
        .is_err()
    );
    // Plain operators keep the claim/local intersection and command list.
    let config = UsersFile {
        users: vec![user("chief", vec![], operator)],
        ..Default::default()
    };
    let principal = paired_principal(
        &config,
        &claims(vec![StreamRole::Admin], Permissions::all(), "primary"),
        "rrls",
        Permission::SendCommands,
        now_ms(),
    )
    .unwrap();
    assert_eq!(principal.permissions, operator);
    assert!(principal.allows_command_name("Pilot"));
    assert!(!principal.allows_command_name("FirmwareUpdate"));
}

#[test]
fn primary_proxy_actor_admin_holds_every_permission() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let manager = AuthManager::new(root.0.join("auth.json"));
    for stored in stored_variants() {
        let config = UsersFile {
            users: vec![user(
                "chief",
                vec![StreamRole::Admin, StreamRole::StreamViewer],
                stored,
            )],
            ..Default::default()
        };
        std::fs::write(manager.path(), serde_json::to_vec(&config).unwrap()).unwrap();
        for permission in Permission::ALL {
            let principal = manager.paired_proxy_actor("CHIEF", *permission).unwrap();
            assert_admin_principal(&principal, "proxy actor");
        }
    }
}
