//! Package selection and refusal rules (LaunchCore docs/seds_package.md,
//! docs/two_bootloader_copies.md) with synthetic artifacts.
use super::package::{Bundle, Source};
use super::plan::*;
use super::test_artifacts::*;
use crate::types::Board;

const VB: Board = Board::ValveBoard;

fn two_copy_package(bootloader_version: u32) -> Source {
    Source::parse(package(
        "ValveBoard26",
        &[
            ("A", image(SLOT_A, [1, 2, 3], 700)),
            ("B", image(SLOT_B, [1, 2, 3], 700)),
        ],
        Some(bundle(bootloader_version, true, 3000)),
    ))
    .unwrap()
}

fn single_copy_package(bootloader_version: u32) -> Source {
    Source::parse(package(
        "Valve_Board26",
        &[
            ("A", image(SLOT_A, [1, 2, 3], 700)),
            ("B", image(SLOT_B, [1, 2, 3], 700)),
        ],
        Some(bundle(bootloader_version, false, 3000)),
    ))
    .unwrap()
}

fn rx(s: SlotStatus) -> Receiver {
    Receiver::Slots(s)
}

#[test]
fn update_kind_names() {
    assert_eq!(UpdateKind::parse(""), Some(UpdateKind::Auto));
    assert_eq!(UpdateKind::parse("Firmware"), Some(UpdateKind::Firmware));
    assert_eq!(
        UpdateKind::parse("bootloader"),
        Some(UpdateKind::Bootloader)
    );
    assert_eq!(UpdateKind::parse("full-image"), Some(UpdateKind::Full));
    assert_eq!(UpdateKind::parse("combined"), Some(UpdateKind::Full));
    assert_eq!(UpdateKind::parse("everything"), None);
}

#[test]
fn decodes_the_slot_receiver_status_answer() {
    let mut raw = [0_u8; 32];
    raw[0] = 0x85;
    raw[8..12].copy_from_slice(&448_u32.to_le_bytes());
    raw[12] = 0;
    raw[13] = 1;
    raw[14] = 1 | 4;
    raw[16..20].copy_from_slice(&SLOT_B.to_le_bytes());
    raw[24..28].copy_from_slice(&5_u32.to_le_bytes());
    let s = SlotStatus::from_raw(&raw);
    assert_eq!(s.target_slot, Some(1));
    assert_eq!(s.target_slot_base, Some(SLOT_B));
    assert_eq!(s.bootloader_copies, 2);
    assert!(s.bootloader_on_trial);
    assert_eq!(s.bootloader_version, 5);
    raw[13] = 0xFF;
    raw[14] = 0;
    let s = SlotStatus::from_raw(&raw);
    assert_eq!((s.target_slot, s.target_slot_base), (None, None));
    assert_eq!(s.bootloader_copies, 0);
}

#[test]
fn package_board_names_match_the_target_board() {
    for name in ["ValveBoard26", "Valve_Board26", "valve-board", "VB"] {
        assert!(package_is_for(VB, name), "{name}");
    }
    assert!(package_is_for(Board::ActuatorBoard, "ActuationBoard"));
    assert!(package_is_for(Board::GatewayBoard, "gateway_board"));
    assert!(package_is_for(Board::DaqBoard, "DAQ-Board"));
    assert!(package_is_for(Board::FlightComputer, "FlightComputer26"));
    assert!(!package_is_for(VB, "H7-Prototype"));
    assert!(!package_is_for(VB, "ActuationBoard"));
}

#[test]
fn firmware_sends_the_image_for_the_boards_target_slot() {
    let source = two_copy_package(6);
    for target in [SLOT_A, SLOT_B] {
        let plan = plan(
            VB,
            &source,
            UpdateKind::Firmware,
            &rx(slots(2, 5, Some(target))),
            false,
        )
        .unwrap();
        assert_eq!(plan.kind, UpdateKind::Firmware);
        assert_eq!(plan.wire, Wire::Slots { begin_kind: 0 });
        assert_eq!(
            u32::from_le_bytes(plan.bytes[68..72].try_into().unwrap()),
            target
        );
        assert_eq!(plan.app_version.as_deref(), Some("1.2.3"));
    }
}

#[test]
fn auto_sends_a_newer_compatible_bootloader_with_the_firmware() {
    let source = two_copy_package(6);
    let plan = plan(
        VB,
        &source,
        UpdateKind::Auto,
        &rx(slots(2, 5, Some(SLOT_B))),
        false,
    )
    .unwrap();
    assert_eq!(plan.kind, UpdateKind::Full);
    assert_eq!(plan.wire, Wire::Slots { begin_kind: 1 });
    assert_eq!(plan.bootloader_version, Some(6));
    let combined = Bundle::parse(plan.bytes).unwrap();
    assert_eq!(combined.bootloader_version, 6);
    assert_eq!(combined.app().unwrap().unwrap().slot_base, SLOT_B);
}

#[test]
fn auto_leaves_out_a_bootloader_that_is_not_newer_and_says_why() {
    let source = two_copy_package(5);
    let plan = plan(
        VB,
        &source,
        UpdateKind::Auto,
        &rx(slots(2, 5, Some(SLOT_A))),
        false,
    )
    .unwrap();
    assert_eq!(plan.kind, UpdateKind::Firmware);
    assert!(plan.notes[0].contains("not newer"), "{:?}", plan.notes);
    let explicit = super::plan::plan(
        VB,
        &source,
        UpdateKind::Bootloader,
        &rx(slots(2, 5, Some(SLOT_A))),
        false,
    );
    assert!(explicit.unwrap_err().contains("not newer"));
}

#[test]
fn single_bootloader_boards_need_an_explicit_acknowledgement() {
    let source = single_copy_package(6);
    let board = rx(slots(0, 5, Some(SLOT_B)));
    // Auto never takes the risk by itself.
    let auto = plan(VB, &source, UpdateKind::Auto, &board, false).unwrap();
    assert_eq!(auto.kind, UpdateKind::Firmware);
    assert!(auto.notes[0].contains("ST-Link"));
    assert!(auto.notes[0].contains(RISK_HEADER));
    for kind in [UpdateKind::Bootloader, UpdateKind::Full] {
        let refused = plan(VB, &source, kind, &board, false).unwrap_err();
        assert!(refused.starts_with("refused:"), "{refused}");
        assert!(refused.contains("power loss") && refused.contains(RISK_VALUE));
        let accepted = plan(VB, &source, kind, &board, true).unwrap();
        assert_eq!(accepted.kind, kind);
        assert!(
            accepted
                .notes
                .iter()
                .any(|n| n.starts_with("accepted risk"))
        );
    }
    let bootloader = plan(VB, &source, UpdateKind::Bootloader, &board, true).unwrap();
    assert!(
        Bundle::parse(bootloader.bytes)
            .unwrap()
            .app()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        plan(VB, &source, UpdateKind::Auto, &board, true)
            .unwrap()
            .kind,
        UpdateKind::Full
    );
}

#[test]
fn a_bootloader_goes_only_onto_a_board_with_the_matching_copy_layout() {
    // RAM-linked (two copies) bootloader onto a single-bootloader board.
    let err = plan(
        VB,
        &two_copy_package(6),
        UpdateKind::Bootloader,
        &rx(slots(0, 5, Some(SLOT_A))),
        true,
    )
    .unwrap_err();
    assert!(err.contains("needs two bootloader copies"), "{err}");
    // Flash-linked bootloader onto a two-copy board.
    let err = plan(
        VB,
        &single_copy_package(6),
        UpdateKind::Full,
        &rx(slots(2, 5, Some(SLOT_A))),
        true,
    )
    .unwrap_err();
    assert!(err.contains("single bootloader"), "{err}");
}

#[test]
fn trials_block_what_the_board_would_refuse() {
    let source = two_copy_package(6);
    let mut on_trial = slots(2, 5, Some(SLOT_A));
    on_trial.bootloader_on_trial = true;
    let err = plan(VB, &source, UpdateKind::Bootloader, &rx(on_trial), false).unwrap_err();
    assert!(err.contains("on trial"));
    // Firmware still goes while only the bootloader copy is on trial.
    assert!(plan(VB, &source, UpdateKind::Firmware, &rx(on_trial), false).is_ok());

    let unconfirmed = rx(slots(2, 5, None));
    for kind in [UpdateKind::Firmware, UpdateKind::Full, UpdateKind::Auto] {
        let err = plan(VB, &source, kind, &unconfirmed, false).unwrap_err();
        assert!(err.contains("unconfirmed trial"), "{kind:?}: {err}");
    }
    // A bootloader alone needs no application slot.
    assert!(plan(VB, &source, UpdateKind::Bootloader, &unconfirmed, false).is_ok());
}

#[test]
fn a_package_for_another_board_or_without_a_bootloader_is_refused() {
    let other = Source::parse(package(
        "H7-Prototype",
        &[("A", image(SLOT_A, [1, 0, 0], 64))],
        None,
    ))
    .unwrap();
    let err = plan(
        VB,
        &other,
        UpdateKind::Firmware,
        &rx(slots(2, 5, Some(SLOT_A))),
        false,
    )
    .unwrap_err();
    assert_eq!(err, "the package is for H7-Prototype, not Valve Board");
    assert!(super::file_refusal(VB, &other, UpdateKind::Auto).is_some());

    let app_only =
        Source::parse(package("VB", &[("A", image(SLOT_A, [1, 0, 0], 64))], None)).unwrap();
    for kind in [UpdateKind::Bootloader, UpdateKind::Full] {
        assert!(super::file_refusal(VB, &app_only, kind).is_some());
        assert!(plan(VB, &app_only, kind, &rx(slots(2, 5, Some(SLOT_A))), true).is_err());
    }
    let err = plan(
        VB,
        &app_only,
        UpdateKind::Firmware,
        &rx(slots(2, 5, Some(SLOT_B))),
        false,
    )
    .unwrap_err();
    assert!(
        err.contains("no image for the board's target slot"),
        "{err}"
    );
}

#[test]
fn delta_receivers_take_deltas_only() {
    let delta_rx = Receiver::Delta {
        max_patch_size: 24_576,
    };
    let package = two_copy_package(6);
    for kind in [UpdateKind::Auto, UpdateKind::Firmware] {
        assert!(
            plan(VB, &package, kind, &delta_rx, true)
                .unwrap_err()
                .contains("deltas only")
        );
    }
    for kind in [UpdateKind::Bootloader, UpdateKind::Full] {
        let err = plan(VB, &package, kind, &delta_rx, true).unwrap_err();
        assert!(err.contains("bundle receiver"), "{err}");
    }
    let image = Source::Image(super::package::Image::parse(image(SLOT_A, [1, 0, 0], 64)).unwrap());
    assert!(
        plan(VB, &image, UpdateKind::Auto, &delta_rx, false)
            .unwrap_err()
            .contains("UART bootloader recovery")
    );
    let delta = Source::Delta(vec![0; 128]);
    let ok = plan(VB, &delta, UpdateKind::Auto, &delta_rx, false).unwrap();
    assert_eq!((ok.kind, ok.wire), (UpdateKind::Firmware, Wire::Delta));
    assert!(plan(VB, &delta, UpdateKind::Bootloader, &delta_rx, true).is_err());
    assert!(super::file_refusal(VB, &delta, UpdateKind::Full).is_some());
    // And a slot receiver does not take a delta.
    let err = plan(
        VB,
        &delta,
        UpdateKind::Firmware,
        &rx(slots(2, 5, Some(SLOT_A))),
        false,
    )
    .unwrap_err();
    assert!(err.contains("not deltas"));
}

#[test]
fn damaged_or_unknown_packages_are_refused() {
    let img = image(SLOT_A, [1, 0, 0], 64);
    let good = package("VB", &[("A", img.clone())], None);
    assert!(Source::parse(good.clone()).is_ok());

    let manifest = |format: u64, hash: &str, base: &str| {
        serde_json::json!({"format": format, "board": "VB", "images": {"A": "a.img"},
            "slot_base": {"A": base}, "sha256": {"a.img": hash}})
    };
    let real_hash = ring::digest::digest(&ring::digest::SHA256, &img)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let members = vec![("a.img".to_string(), img.clone())];
    let cases = [
        (
            manifest(2, &real_hash, "0x90040000"),
            "unsupported package format",
        ),
        (
            manifest(1, &"0".repeat(64), "0x90040000"),
            "does not match its SHA-256",
        ),
        (manifest(1, &real_hash, "0x91040000"), "the manifest says"),
    ];
    for (manifest, expected) in cases {
        let err = Source::parse(package_with_manifest(&manifest, &members)).unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
    let mut corrupt = img.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 1;
    assert!(super::package::Image::parse(corrupt).is_err());
    let mut truncated = good;
    truncated.truncate(truncated.len() - 30);
    assert!(Source::parse(truncated).is_err());
    assert!(Source::parse(b"not firmware".to_vec()).is_err());
}

#[test]
fn recognises_each_artifact_and_summarises_it() {
    let s = two_copy_package(6).summary();
    assert_eq!(s.artifact, "seds_package");
    assert_eq!(s.board.as_deref(), Some("ValveBoard26"));
    assert_eq!(s.bootloader_version, Some(6));
    assert_eq!(s.bootloader_needs_two_copies, Some(true));
    assert_eq!(s.signed, Some(false));
    assert_eq!(s.slots.len(), 2);
    assert!(s.offers_firmware && s.offers_bootloader && s.offers_full);

    let b = Source::parse(bundle(7, false, 512)).unwrap().summary();
    assert_eq!(b.artifact, "launchcore_bundle");
    assert!(!b.offers_firmware && b.offers_bootloader && !b.offers_full);
    let i = Source::parse(image(SLOT_B, [2, 0, 1], 64))
        .unwrap()
        .summary();
    assert_eq!(
        (i.artifact, i.app_version.as_deref()),
        ("launchcore_image", Some("2.0.1"))
    );
    assert!(i.offers_firmware && !i.offers_bootloader);
}

#[test]
fn availability_follows_the_boards_answer_and_the_file() {
    let states = |k: &[KindAvailability]| k.iter().map(|k| k.state).collect::<Vec<_>>();
    assert_eq!(
        states(&kinds(VB, None, None)),
        ["available", "unknown", "unknown"]
    );
    let delta_rx = Receiver::Delta { max_patch_size: 1 };
    let delta_kinds = kinds(VB, Some(&delta_rx), None);
    assert_eq!(
        states(&delta_kinds),
        ["available", "unavailable", "unavailable"]
    );
    assert!(
        delta_kinds[1]
            .reason
            .as_ref()
            .unwrap()
            .contains("bundle receiver")
    );
    let single = rx(slots(0, 5, Some(SLOT_A)));
    assert_eq!(
        states(&kinds(VB, Some(&single), None)),
        [
            "available",
            "needs_acknowledgement",
            "needs_acknowledgement"
        ]
    );
    let two = rx(slots(2, 5, Some(SLOT_A)));
    assert_eq!(states(&kinds(VB, Some(&two), None)), ["available"; 3]);
    let source = single_copy_package(6);
    assert_eq!(
        states(&kinds(VB, Some(&single), Some(&source))),
        [
            "available",
            "needs_acknowledgement",
            "needs_acknowledgement"
        ]
    );
    assert_eq!(
        states(&kinds(VB, Some(&two), Some(&source))),
        ["available", "unavailable", "unavailable"]
    );
    assert_eq!(
        states(&kinds(Board::GroundStation, None, None)),
        ["unavailable"; 3]
    );
}

#[test]
fn auto_never_sends_a_bootloader_from_a_file_that_names_no_board() {
    let board = rx(slots(2, 5, Some(SLOT_A)));
    let app = super::package::Image::parse(image(SLOT_A, [1, 2, 3], 300)).unwrap();
    let combined = Bundle::parse(bundle(6, true, 1000))
        .unwrap()
        .with_app(Some(&app))
        .unwrap();
    let raw = Source::parse(combined.bytes).unwrap();
    let auto = plan(VB, &raw, UpdateKind::Auto, &board, true).unwrap();
    assert_eq!(auto.kind, UpdateKind::Firmware);
    assert!(auto.notes[0].contains("names no board"), "{:?}", auto.notes);
    // Asked for by name, it is refused too: only a package naming the board
    // carries a bootloader.
    for kind in [UpdateKind::Full, UpdateKind::Bootloader] {
        for accept_risk in [false, true] {
            let err = plan(VB, &raw, kind, &board, accept_risk).unwrap_err();
            assert_eq!(err, RAW_BUNDLE_BOOTLOADER, "{kind:?}");
        }
        assert_eq!(
            super::file_refusal(VB, &raw, kind).as_deref(),
            Some(RAW_BUNDLE_BOOTLOADER)
        );
    }
    // The firmware in the same raw bundle still goes.
    assert_eq!(
        plan(VB, &raw, UpdateKind::Firmware, &board, false)
            .unwrap()
            .kind,
        UpdateKind::Firmware
    );
    let bootloader_only = Source::parse(bundle(6, true, 1000)).unwrap();
    let err = plan(VB, &bootloader_only, UpdateKind::Auto, &board, true).unwrap_err();
    assert!(err.contains("names no board"), "{err}");
    // The same bootloader from a package naming this board goes with auto.
    assert_eq!(
        plan(VB, &two_copy_package(6), UpdateKind::Auto, &board, false)
            .unwrap()
            .kind,
        UpdateKind::Full
    );
}
