use super::*;
#[test]
fn framing_offer_origin_never_certifies_a_completed_owner() {
    for kind in [SETTINGS, DOWN_DATA] {
        for action in [None, Some(settings_framing::Action::Legacy)] {
            let mut mesh = Mesh::new(Role::Primary, 1);
            mesh.enqueue(
                Outgoing {
                    command: true,
                    bytes: encode(kind, b"owner"),
                },
                0,
                0,
            );
            let mut tx = mesh.begin_transmission(0).unwrap();
            // Invalid mixed shapes must not turn the new protocol-only tag
            // into ordinary-data or legacy-reply credit.
            tx.queued.settings_origin = SettingsOrigin::FramingOffer;
            tx.settings_action = action;
            assert_eq!(tx.ordinary_background_service_bytes(), 0);
            assert_eq!(tx.completed_ordinary_owner_bytes(), 0);
        }
    }
}
#[test]
fn unpaired_standby_rrls_still_receives_a_bundle_sized_pairing_reply() {
    // Live 2026-11-08: HELLO/KEY/REVEAL fit one frame, but the primary's
    // 110-byte BUNDLE went to the framing layer, which failed closed
    // because an unpaired standby RRLS sends no READY and has no
    // authenticated settings presence. Pairing frames now travel whole.
    let mut bundle = crate::station_pairing::exchange::MAGIC.to_vec();
    bundle.push(4);
    bundle.extend([7u8; 16 + 90]);
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enable_settings_framing();
    assert!(!mesh.settings_available(0));
    assert!(mesh.queue_station_pairing(&bundle, 0));
    let tx = mesh.begin_mode_reply_transmission(0).unwrap();
    assert_ne!(tx.settings_action, Some(settings_framing::Action::Probe));
    let (kind, body) = decode(&tx.frame().bytes).unwrap();
    assert_eq!(kind, SETTINGS);
    assert_eq!(body, bundle.as_slice());
    // Pairing link evidence is short-lived and grants no settings presence.
    mesh.note_pairing_peer(0);
    assert!(mesh.pairing_peer_fresh(PAIRING_PEER_AGE_MS - 1));
    assert!(!mesh.pairing_peer_fresh(PAIRING_PEER_AGE_MS));
    assert!(!mesh.settings_available(0));
}

#[test]
fn completed_owner_negotiated_reply_has_legacy_action_only_after_probe_timeout() {
    let legacy = include_bytes!("../comms/fixtures/legacy374-settings-body.bin");
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enable_settings_framing();
    // Real peer presence, but deliberately no negotiated OFFER.
    mesh.relay_seen = Some(0);
    assert!(mesh.queue_operating_mode_reply(&legacy[4..legacy.len() - 4], 0));
    let probe = mesh.begin_mode_reply_transmission(0).unwrap();
    assert_eq!(probe.settings_action, Some(settings_framing::Action::Probe));
    assert_eq!(probe.frame().bytes.len() + 4, 56);
    assert_eq!(probe.completed_ordinary_owner_bytes(), 0);
    mesh.note_settings_physical_prefix(&probe, 56);
    mesh.note_settings_counted_drain(&probe, None);
    mesh.finish_transmission(probe, true);
    let tx = mesh.begin_mode_reply_transmission(800).unwrap();
    assert_eq!(tx.settings_action, Some(settings_framing::Action::Legacy));
    assert_eq!(tx.queued.settings_origin, SettingsOrigin::Reply);
    assert_eq!(tx.frame().bytes, from_rr_v1_for_test(legacy));
    assert_eq!(tx.completed_ordinary_owner_bytes(), 371);
    assert_eq!(tx.successful_ordinary_service_bytes(), 0);
}
#[test]
fn completed_owner_negotiation_actions_require_trusted_physical_legacy_settings() {
    for action in [
        None,
        Some(settings_framing::Action::Legacy),
        Some(settings_framing::Action::Probe),
        Some(settings_framing::Action::Fragment(0)),
    ] {
        for kind in [SETTINGS, settings_framing::KIND, DOWN_DATA, HOST_CONTROL] {
            for trusted in [false, true] {
                let mut mesh = Mesh::new(Role::Primary, 1);
                mesh.enqueue(
                    Outgoing {
                        command: true,
                        bytes: encode(kind, b"owner"),
                    },
                    0,
                    0,
                );
                if trusted {
                    mesh.queue.back_mut().unwrap().settings_origin = SettingsOrigin::Settings;
                }
                let mut tx = mesh.begin_transmission(0).unwrap();
                tx.settings_action = action;
                let expected = match action {
                    None => kind == DOWN_DATA || (kind == SETTINGS && trusted),
                    Some(settings_framing::Action::Legacy) => kind == SETTINGS && trusted,
                    Some(
                        settings_framing::Action::Probe | settings_framing::Action::Fragment(_),
                    ) => false,
                };
                assert_eq!(
                    tx.completed_ordinary_owner_bytes(),
                    if expected {
                        tx.frame().bytes.len() + 4
                    } else {
                        0
                    },
                    "action={action:?} physical kind={kind} trusted={trusted}"
                );
                assert_eq!(
                    tx.successful_ordinary_service_bytes(),
                    if kind == DOWN_DATA {
                        tx.frame().bytes.len() + 4
                    } else {
                        0
                    },
                    "separate ordinary bank remains unchanged"
                );
            }
        }
    }
}
#[test]
fn only_ordinary_data_or_typed_whole_legacy_settings_certifies_an_owner() {
    for kind in [
        DOWN_DATA,
        UP_DATA,
        AV_BAY_DATA,
        SETTINGS,
        HOST_CONTROL,
        settings_framing::KIND,
        HEALTH,
    ] {
        let mut mesh = Mesh::new(Role::Primary, 1);
        mesh.enqueue(
            Outgoing {
                command: true,
                bytes: encode(kind, b"payload"),
            },
            0,
            0,
        );
        mesh.queue.back_mut().unwrap().settings_origin = SettingsOrigin::Settings;
        let tx = mesh.begin_transmission(0).unwrap();
        let expected = if matches!(kind, DOWN_DATA | UP_DATA | AV_BAY_DATA | SETTINGS) {
            tx.frame().bytes.len() + 4
        } else {
            0
        };
        assert_eq!(
            tx.completed_ordinary_owner_bytes(),
            expected,
            "physical kind{kind}"
        );
    }
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(SETTINGS, b"opaque"),
        },
        0,
        0,
    );
    let tx = mesh.begin_transmission(0).unwrap();
    assert_eq!(
        tx.completed_ordinary_owner_bytes(),
        0,
        "untagged opaque SETTINGS cannot certify"
    );
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(DOWN_DATA, b"urgent"),
        },
        255,
        0,
    );
    let tx = mesh.begin_transmission(0).unwrap();
    assert_eq!(
        tx.completed_ordinary_owner_bytes(),
        0,
        "urgent frame cannot certify"
    );
}
