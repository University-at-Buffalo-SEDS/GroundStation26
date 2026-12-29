use super::*;
#[test]
fn testing_mode_is_explicit_in_local_signed_display_and_persisted_metadata() {
    if crate::runtime_mode::is_testing() {
        assert_eq!(local_mode(), Mode::Testing);
    }
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let pair = fixture(&root, "rrls", 1);
    let mut signed = Runtime::new(&pair, true, root.join("signed-testing")).unwrap();
    let nonce = "b".repeat(32);
    waiting(&mut signed, &nonce, 0);
    let wire = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce,
            generation: 1,
            mode: Mode::Testing,
        },
    )
    .unwrap();
    signed.receive(&pair, &wire, 1).unwrap();
    assert_eq!(signed.mode, Some(Mode::Testing));
    assert_eq!(
        Runtime::new(&pair, true, root.join("signed-testing"))
            .unwrap()
            .mode,
        Some(Mode::Testing)
    );
    let mut display = DisplayRuntime::new(true, root.join("display-testing")).unwrap();
    display.connect(Some(7));
    display.pending = Some((123, 0));
    let wire = display_frame(7, 123, Some(Mode::Testing));
    assert_eq!(wire.len(), 25);
    assert_eq!(wire[24], 3);
    display.receive(&wire, 1).unwrap();
    assert_eq!(display.mode, Some(Mode::Testing));
    assert_eq!(
        DisplayRuntime::new(true, root.join("display-testing"))
            .unwrap()
            .mode,
        Some(Mode::Testing)
    );
    assert_eq!(
        serde_json::to_string(&Mode::Testing).unwrap(),
        "\"testing\""
    );
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn default_direct_mesh_syncs_without_pairing_voice_ready_or_document_presence() {
    use crate::rrls::{Mesh, Role};
    let root = root();
    let mut gs = Mesh::new(Role::Primary, 42);
    let mut rr = Mesh::new(Role::Rrls, 73);
    gs.tick(0);
    let health = gs.pop(0).unwrap();
    assert!(rr.incoming(health.command, &health.bytes, 0).is_none());
    assert_eq!(rr.operating_mode_session(0), Some(42));
    assert!(
        !gs.settings_available(0),
        "direct mode has no READY or signed settings presence"
    );
    let mut observer = DisplayRuntime::new(true, root.join("observer")).unwrap();
    observer.connect(rr.operating_mode_session(0));
    observer.pending = Some((123, 0));
    assert!(rr.queue_settings(&display_frame(42, 123, None), 0));
    let query = rr.pop(0).unwrap();
    assert!(gs.incoming(query.command, &query.bytes, 0).is_none());
    let mut primary = DisplayRuntime::new(false, root.join("primary")).unwrap();
    primary.connect(gs.operating_mode_session(0));
    primary
        .receive(&gs.take_operating_mode().unwrap(), 0)
        .unwrap();
    let reply = primary.reply.take().unwrap();
    assert!(
        !gs.queue_settings(&reply, 0),
        "document admission stays unavailable"
    );
    assert!(
        gs.queue_operating_mode_reply(&reply, 0),
        "validated mode reply alone can bootstrap"
    );
    assert!(
        !gs.settings_available(0),
        "reply does not create settings authority/presence"
    );
    let reply = gs.pop(0).unwrap();
    assert!(rr.incoming(reply.command, &reply.bytes, 0).is_none());
    observer
        .receive(&rr.take_operating_mode().unwrap(), 0)
        .unwrap();
    assert_eq!(observer.mode, Some(local_mode()));
    assert!(observer.snapshot(0).synchronized);
    assert!(observer.persisted);
    assert!(rr.take_settings().is_none());
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn unpaired_display_roundtrip_persists_stale_and_binds_live_session_nonce() {
    let root = root();
    let path = root.join("display.json");
    let mut rr = DisplayRuntime::new(true, path.clone()).unwrap();
    assert_eq!(rr.snapshot(0).effective_mode, None);
    rr.connect(Some(44));
    rr.pending = Some((123, 100));
    let wire = display_frame(44, 123, Some(Mode::Hitl));
    assert!(
        rr.receive(&display_frame(43, 123, Some(Mode::Normal)), 101)
            .is_err()
    );
    assert!(
        rr.receive(&display_frame(44, 124, Some(Mode::Normal)), 101)
            .is_err()
    );
    rr.receive(&wire, 102).unwrap();
    assert_eq!(rr.snapshot(102).effective_mode, Some(Mode::Hitl));
    assert!(
        crate::layout::default_layout_path(rr.snapshot(102).effective_mode.unwrap())
            .ends_with("layout_hitl.json")
    );
    assert!(rr.snapshot(102).synchronized);
    assert_eq!(rr.snapshot(102).authority, "mesh_session");
    assert!(rr.receive(&wire, 103).is_err());
    let restored = DisplayRuntime::new(true, path).unwrap();
    assert_eq!(restored.mode, Some(Mode::Hitl));
    assert!(!restored.snapshot(104).synchronized);
    assert!(
        crate::layout::default_layout_path(restored.snapshot(104).effective_mode.unwrap())
            .ends_with("layout_hitl.json")
    );
    rr.connect(None);
    assert!(!rr.snapshot(105).synchronized);
    assert!(rr.receive(&wire, 105).is_err());
    rr.connect(Some(45));
    rr.pending = Some((123, 106));
    assert!(rr.receive(&wire, 107).is_err());
    rr.pending = Some((555, 107));
    rr.path = root.clone();
    assert!(
        rr.receive(&display_frame(45, 555, Some(Mode::Normal)), 108)
            .is_err()
    );
    assert_eq!(rr.mode, Some(Mode::Hitl));
    assert_eq!(rr.pending, Some((555, 107)));
    // Unchanged renewal performs no disk write, even with an unwritable destination.
    rr.receive(&display_frame(45, 555, Some(Mode::Hitl)), 109)
        .unwrap();
    rr.path = root.join("display-transition.json");
    rr.pending = Some((556, 110));
    rr.receive(&display_frame(45, 556, Some(Mode::Normal)), 111)
        .unwrap();
    assert!(
        crate::layout::default_layout_path(rr.snapshot(111).effective_mode.unwrap())
            .ends_with("layout.json")
    );
    rr.pending = Some((557, 112));
    rr.receive(&display_frame(45, 557, Some(Mode::Hitl)), 113)
        .unwrap();
    assert!(
        crate::layout::default_layout_path(rr.snapshot(113).effective_mode.unwrap())
            .ends_with("layout_hitl.json")
    );
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn synchronized_mode_stays_latched_until_disconnect_or_session_replacement() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let pair = fixture(&root, "rrls", 1);
    let mut signed = Runtime::new(&pair, true, root.join("signed-latch")).unwrap();
    signed.connect_mesh(true, Some(42));
    let nonce = "a".repeat(32);
    signed.pending = Some((nonce.clone(), 1));
    let wire = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce,
            generation: 1,
            mode: Mode::Hitl,
        },
    )
    .unwrap();
    signed.receive(&pair, &wire, 2).unwrap();
    let mut display = DisplayRuntime::new(true, root.join("display-latch")).unwrap();
    display.connect(Some(42));
    display.pending = Some((123, 1));
    display
        .receive(&display_frame(42, 123, Some(Mode::Hitl)), 2)
        .unwrap();
    for now in [30_002, 90_002, 3_600_002] {
        signed.step(&pair, true, now).unwrap();
        display.step(now);
        assert!(signed.pending.is_none(), "no periodic signed mode query");
        assert!(display.pending.is_none(), "no periodic display mode query");
        assert!(signed.last_sent.is_none());
        assert!(display.last_sent.is_none());
        assert!(signed.snapshot(now).synchronized);
        assert!(display.snapshot(now).synchronized);
        assert_eq!(signed.mode, Some(Mode::Hitl));
        assert_eq!(display.mode, Some(Mode::Hitl));
    }
    signed.connect_mesh(false, None);
    display.connect(None);
    assert!(!signed.snapshot(3_600_003).synchronized);
    assert!(!display.snapshot(3_600_003).synchronized);
    assert_eq!(signed.mode, Some(Mode::Hitl));
    assert_eq!(display.mode, Some(Mode::Hitl));
    signed.connect_mesh(true, Some(43));
    display.connect(Some(43));
    assert!(signed.last_verified.is_none());
    assert!(display.verified.is_none());
    assert!(signed.persisted && display.persisted);
    // A new boot session must invalidate the latch even if no worker tick
    // happened to sample the disconnected interval.
    signed.last_verified = Some(3_600_004);
    signed.connect_mesh(true, Some(44));
    assert!(signed.last_verified.is_none());
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn unpaired_primary_only_answers_current_session_query_and_cannot_change_build() {
    let root = root();
    let mut gs = DisplayRuntime::new(false, root.join("primary")).unwrap();
    gs.connect(Some(8));
    gs.receive(&display_frame(8, 123, None), 1).unwrap();
    assert_eq!(gs.reply, Some(display_frame(8, 123, Some(local_mode()))));
    assert!(
        gs.receive(&display_frame(8, 123, Some(Mode::Hitl)), 2)
            .is_err()
    );
    assert!(gs.receive(&display_frame(7, 123, None), 2).is_err());
    gs.connect(Some(9));
    assert!(gs.reply.is_none());
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn paired_reconnect_invalidates_old_challenge_and_queued_reply() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let rr = fixture(&root, "rrls", 1);
    let mut rt = Runtime::new(&rr, true, root.join("saved")).unwrap();
    waiting(&mut rt, "abc", 0);
    let old = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce: "abc".into(),
            generation: 1,
            mode: Mode::Hitl,
        },
    )
    .unwrap();
    rt.reply = Some(vec![1]);
    rt.connect(false);
    rt.connect(true);
    assert!(rt.reply.is_none());
    assert!(rt.pending.is_none());
    assert!(rt.receive(&rr, &old, 1).is_err());
    assert_eq!(rt.mode, None);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn signed_authority_never_accepts_unsigned_display_messages() {
    let root = root();
    let pair = fixture(&root, "rrls", 1);
    assert!(open(&pair, &display_frame(1, 2, Some(Mode::Hitl))).is_err());
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn rrls_signed_mode_sync_follows_the_simulated_primary() {
    use crate::rrls::{Mesh, Role};
    let root = root();
    crate::rrls_sim_primary::write_pairing(&root).unwrap();
    let rr_pairing = Pairing::from_file(&root.join("rrls/pairing.json")).unwrap();
    let gs_pairing = Pairing::from_file(&root.join("primary/pairing.json")).unwrap();
    let mut gs =
        crate::rrls_sim_primary::SimulatedPrimary::new(gs_pairing, root.join("generation"))
            .unwrap();
    let mut rr = Mesh::new(Role::Rrls, 5);
    let mut observer = Runtime::new(&rr_pairing, true, root.join("rrls-mode")).unwrap();
    let mut up = Vec::new();
    for step in 0..40u64 {
        let now = step * 50;
        for frame in gs.step(now, std::mem::take(&mut up)) {
            rr.incoming(frame.command, &frame.bytes, now);
        }
        observer.connect_mesh(rr.settings_available(now), rr.operating_mode_session(now));
        while let Some(wire) = rr.take_operating_mode() {
            observer.receive(&rr_pairing, &wire, now).unwrap();
        }
        if observer.connected && observer.last_verified.is_none() && observer.pending.is_none() {
            let nonce = format!("{:032x}", rand::random::<u128>());
            observer.pending = Some((nonce.clone(), now));
            let query = seal(
                &rr_pairing,
                crate::rrls_sim_primary::PRIMARY_ID,
                Message::Query { nonce },
            )
            .unwrap();
            assert!(rr.queue_settings(&query, now));
        }
        rr.tick(now);
        while let Some(frame) = rr.pop(now) {
            up.push((frame.command, frame.bytes));
        }
    }
    let snapshot = observer.snapshot(2_000);
    assert_eq!(snapshot.effective_mode, Some(local_mode()));
    assert!(snapshot.synchronized && snapshot.persisted);
    assert_eq!(
        snapshot.primary_station.as_deref(),
        Some(crate::rrls_sim_primary::PRIMARY_ID)
    );
    std::fs::remove_dir_all(root).unwrap();
}
/// pyroI (candidate 7ad9582): RRLS-issued commands over the relay were
/// 503 "matching current mode". The relaying RRLS misses runs of HEALTH;
/// each 2 s gap dropped its mode session, cleared the verified mode, and
/// re-verifying needed a round trip across the hidden node. A 3 s gap must
/// keep the verified mode, like the paired control link (6 s).
#[test]
fn rrls_mode_sync_survives_a_three_second_health_gap() {
    use crate::rrls::{Mesh, Role};
    let root = root();
    crate::rrls_sim_primary::write_pairing(&root).unwrap();
    let rr_pairing = Pairing::from_file(&root.join("rrls/pairing.json")).unwrap();
    let gs_pairing = Pairing::from_file(&root.join("primary/pairing.json")).unwrap();
    let mut gs =
        crate::rrls_sim_primary::SimulatedPrimary::new(gs_pairing, root.join("generation"))
            .unwrap();
    let mut rr = Mesh::new(Role::Rrls, 5);
    let mut observer = Runtime::new(&rr_pairing, true, root.join("rrls-mode")).unwrap();
    let mut up = Vec::new();
    for step in 0..100u64 {
        let now = step * 50;
        let frames = gs.step(now, std::mem::take(&mut up));
        // 2 s to 5 s: hidden-node collisions, the RRLS hears nothing.
        if !(2_000..5_000).contains(&now) {
            for frame in frames {
                rr.incoming(frame.command, &frame.bytes, now);
            }
        }
        let (connected, session) = mode_link(&rr, now);
        observer.connect_mesh(connected, session);
        while let Some(wire) = rr.take_operating_mode() {
            observer.receive(&rr_pairing, &wire, now).unwrap();
        }
        if observer.connected && observer.last_verified.is_none() && observer.pending.is_none() {
            let nonce = format!("{:032x}", rand::random::<u128>());
            observer.pending = Some((nonce.clone(), now));
            let query = seal(
                &rr_pairing,
                crate::rrls_sim_primary::PRIMARY_ID,
                Message::Query { nonce },
            )
            .unwrap();
            assert!(rr.queue_settings(&query, now));
        }
        rr.tick(now);
        while let Some(frame) = rr.pop(now) {
            if !(2_000..5_000).contains(&now) {
                up.push((frame.command, frame.bytes));
            }
        }
        if now == 1_950 {
            assert!(
                observer.snapshot(now).synchronized,
                "synchronized before the gap"
            );
        }
        if (2_000..5_000).contains(&now) {
            assert!(
                observer.snapshot(now).synchronized,
                "still synchronized {} ms into the gap",
                now - 2_000
            );
        }
    }
    // The bound holds the other way too: past PROXY_LEASE_MS without
    // HEALTH the mode session ends and the verified mode is dropped.
    let silent_from = 10_000;
    for step in 0..80u64 {
        let now = silent_from + step * 100;
        let (connected, session) = mode_link(&rr, now);
        observer.connect_mesh(connected, session);
        rr.tick(now);
        while rr.pop(now).is_some() {}
    }
    assert!(
        !observer.snapshot(silent_from + 7_900).synchronized,
        "mode dropped once HEALTH is gone for over 6 s"
    );
    std::fs::remove_dir_all(root).unwrap();
}
fn fixture(root: &Path, id: &str, seed: u8) -> Pairing {
    let key = root.join(format!("{id}-{seed}.seed"));
    std::fs::write(&key, [seed; 32]).unwrap();
    let peer = if id == "gs" { "rrls" } else { "gs" };
    let role = if id == "gs" { "rrls" } else { "primary" };
    let config = root.join(format!("{id}-{seed}.json"));
    std::fs::write(&config,serde_json::to_vec(&serde_json::json!({"version":1,"installation_id":"launch","station_id":id,"signing_seed_file":key.file_name().unwrap().to_str().unwrap(),"peers":[{"id":peer,"role":role,"urls":[]}]})).unwrap()).unwrap();
    Pairing::from_file(&config).unwrap()
}
fn root() -> PathBuf {
    // A folder inside: saves put their `.mode-pending` file beside the path.
    let p = crate::test_tmp::dir("gs-mode-test").join("root");
    std::fs::create_dir_all(&p).unwrap();
    p
}
fn waiting(rr: &mut Runtime, nonce: &str, now: u64) {
    rr.connected = true;
    rr.pending = Some((nonce.into(), now));
}
#[test]
fn signed_primary_mode_persists_and_restores_stale_without_rewriting_renewal() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let rr = fixture(&root, "rrls", 1);
    let mut rt = Runtime::new(&rr, true, root.join("saved-mode")).unwrap();
    let nonce = "a".repeat(32);
    waiting(&mut rt, &nonce, 0);
    let wire = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce: nonce.clone(),
            generation: 1,
            mode: Mode::Hitl,
        },
    )
    .unwrap();
    rt.receive(&rr, &wire, 1).unwrap();
    assert_eq!(rt.mode, Some(Mode::Hitl));
    assert!(rt.snapshot(1).synchronized);
    let restored = Runtime::new(&rr, true, root.join("saved-mode")).unwrap();
    assert_eq!(restored.mode, Some(Mode::Hitl));
    assert!(!restored.snapshot(2).synchronized);
    assert!(restored.persisted);
    assert!(
        rt.receive(&rr, &wire, 2).is_err(),
        "consumedchallenge cannot renew freshness"
    );
    rt.path = root.clone();
    waiting(&mut rt, &nonce, 3);
    rt.receive(&rr, &wire, 4).unwrap();
    assert_eq!(
        rt.mode,
        Some(Mode::Hitl),
        "unchangedmode renewal must not write to nowinvalid destination"
    );
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn wrong_key_nonce_generation_and_role_cannot_mutate_mode() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let rr = fixture(&root, "rrls", 1);
    let wrong = fixture(&root, "gs", 2);
    let mut rt = Runtime::new(&rr, true, root.join("mode")).unwrap();
    let nonce = "b".repeat(32);
    waiting(&mut rt, &nonce, 10);
    let signed = |key: &Pairing, n: String, generation, mode| {
        seal(
            key,
            "rrls",
            Message::Reply {
                nonce: n,
                generation,
                mode,
            },
        )
        .unwrap()
    };
    assert!(
        rt.receive(&rr, &signed(&wrong, nonce.clone(), 1, Mode::Hitl), 11)
            .is_err()
    );
    assert!(
        rt.receive(&rr, &signed(&gs, "c".repeat(32), 1, Mode::Hitl), 11)
            .is_err()
    );
    assert!(rt.mode.is_none());
    rt.receive(&rr, &signed(&gs, nonce.clone(), 2, Mode::Hitl), 11)
        .unwrap();
    waiting(&mut rt, &nonce, 12);
    assert!(
        rt.receive(&rr, &signed(&gs, nonce.clone(), 1, Mode::Normal), 13)
            .is_err()
    );
    assert!(
        rt.receive(&rr, &signed(&gs, nonce.clone(), 2, Mode::Normal), 13)
            .is_err()
    );
    assert_eq!(rt.mode, Some(Mode::Hitl));
    rt.connected = false;
    assert!(
        rt.receive(&rr, &signed(&gs, nonce.clone(), 3, Mode::Normal), 14)
            .is_err()
    );
    waiting(&mut rt, &nonce, 15);
    assert!(
        rt.receive(
            &rr,
            &signed(&gs, nonce, 3, Mode::Normal),
            CHALLENGE_TTL_MS + 16
        )
        .is_err()
    );
    let mut primary = Runtime::new(&gs, false, root.join("primary-generation")).unwrap();
    let illegal = seal(
        &rr,
        "gs",
        Message::Reply {
            nonce: "d".repeat(32),
            generation: 100,
            mode: Mode::Hitl,
        },
    )
    .unwrap();
    assert!(primary.receive(&gs, &illegal, 17).is_err());
    assert!(primary.mode.is_none());
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn durable_write_failure_keeps_last_effective_mode_and_nonce() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let rr = fixture(&root, "rrls", 1);
    let mut rt = Runtime::new(&rr, true, root.join("mode")).unwrap();
    let nonce = "e".repeat(32);
    waiting(&mut rt, &nonce, 0);
    let first = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce: nonce.clone(),
            generation: 1,
            mode: Mode::Normal,
        },
    )
    .unwrap();
    rt.receive(&rr, &first, 1).unwrap();
    rt.path = root.clone();
    waiting(&mut rt, &nonce, 2);
    let update = seal(
        &gs,
        "rrls",
        Message::Reply {
            nonce: nonce.clone(),
            generation: 2,
            mode: Mode::Hitl,
        },
    )
    .unwrap();
    assert!(rt.receive(&rr, &update, 3).is_err());
    assert_eq!(rt.mode, Some(Mode::Normal));
    assert_eq!(rt.generation, 1);
    assert_eq!(rt.pending.as_ref().unwrap().0, nonce);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn primary_generation_advances_once_per_restart_and_legacy_is_not_normal() {
    let root = root();
    let gs = fixture(&root, "gs", 1);
    let p = root.join("epoch");
    assert_eq!(Runtime::new(&gs, false, p.clone()).unwrap().generation, 1);
    assert_eq!(Runtime::new(&gs, false, p).unwrap().generation, 2);
    assert!(open(&gs, b"normal").is_err());
    assert!(Snapshot::unknown().effective_mode.is_none());
    std::fs::remove_dir_all(root).unwrap();
}
