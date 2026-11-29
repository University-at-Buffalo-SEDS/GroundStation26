use super::*;
fn owner() -> (Capacity, Instant) {
    let wall = Instant::now();
    let mut cap = Capacity::new(32_000, 15, 16);
    cap.committed(wall, Some(29_929), 374);
    cap.drained_virtual(29_962_000);
    cap.certify_completed_ordinary_owner(374, true);
    (cap, wall)
}
#[test]
fn full_exact_ordinary_certification_is_required() {
    let wall = Instant::now();
    let mut cap = Capacity::new(32_000, 15, 16);
    cap.certify_completed_ordinary_owner(0, true);
    assert!(!cap.completed_ordinary_owner);
    cap.committed(wall, Some(29_929), 374);
    cap.certify_completed_ordinary_owner(374, false);
    assert!(
        !cap.completed_ordinary_owner,
        "drain error cannot certify full accepted bytes"
    );
    let mut cap = Capacity::new(32_000, 15, 16);
    cap.committed(wall, Some(29_929), 8);
    assert!(
        !cap.completed_ordinary_owner,
        "partial/error cannot certify itself"
    );
    cap.certify_completed_ordinary_owner(374, true);
    assert!(!cap.completed_ordinary_owner, "wrong owner byte count");
    let (mut cap, wall) = owner();
    assert!(cap.completed_ordinary_owner);
    cap.committed(wall, Some(30_020), 1);
    assert!(!cap.completed_ordinary_owner);
    cap.certify_completed_ordinary_owner(374, true);
    assert!(
        !cap.completed_ordinary_owner,
        "stale completion cannot revive owner"
    );
}
#[test]
fn fresh_control_consumes_one_owner_and_preserves_every_air_byte() {
    let (mut cap, wall) = owner();
    let before = cap.next_air_virtual_ms();
    assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
    assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
    assert_eq!(
        cap.next_air_virtual_ms(),
        before,
        "readiness is not consumption"
    );
    cap.committed_command(wall, Some(30_020), (1, 55), true, 55, true);
    assert_eq!(cap.next_air_virtual_ms(), Some(30_698));
    assert!(cap.early_frame_outstanding);
    assert!(!cap.completed_ordinary_owner);
    assert!(!cap.ready_for_command(wall, Some(30_020), 2, 55, true));
    assert!(!cap.ready(wall, Some(30_697)));
    assert!(cap.ready(wall, Some(30_698)));
}
#[test]
fn existing_155ms_and_noncanonical_paths_do_not_gain_a_permit() {
    let (cap, wall) = owner();
    assert!(!cap.ready_for(wall, Some(30_020), true));
    assert!(!cap.ready_for_existing_command(wall, Some(30_020), 1, 55, true));
    assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, false));
    assert!(!cap.ready_for_command(wall, Some(30_020), 1, 193, true));
    assert!(!cap.ready_for_command(wall, Some(30_020), 1, 0, true));
}
#[test]
fn queued_pair_is_one_permit_with_separate_original_overheads() {
    let (mut cap, wall) = owner();
    assert!(cap.ready_for_command_batch(wall, Some(30_020), &[1, 2], 116));
    cap.committed_canonical_command_batch(wall, Some(30_020), [55, 61], [1, 2], 116);
    assert_eq!(cap.next_air_virtual_ms(), Some(30_827));
    assert!(cap.close_command_batch(wall, Some(30_020), [1, 2]));
    assert!(cap.replayed_command(1) && cap.replayed_command(2));
    assert!(!cap.ready_for_command_batch(wall, Some(30_021), &[3, 4], 116));
}
#[test]
fn prior_unpaid_loan_cannot_become_an_ordinary_owner() {
    let (mut cap, wall) = owner();
    cap.committed(wall, Some(30_020), 35);
    cap.certify_completed_ordinary_owner(35, true);
    assert!(!cap.completed_ordinary_owner);
    assert!(!cap.ready_for_command(wall, Some(30_021), 2, 55, true));
}
#[test]
fn recent_command_and_receipt_history_still_prevents_fresh_reclassification() {
    let (mut cap, wall) = owner();
    assert!(cap.close_packet_batch_for_contract(wall, Some(29_930), Some((1, false))));
    assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, true));
    assert!(!cap.ready_for_command_batch(wall, Some(30_020), &[2, 1], 116));
    assert!(cap.ready_for_receipt(wall, Some(30_020), 1, 63));
    cap.close_packet_batch_for_contract(wall, Some(29_930), Some((1, true)));
    assert!(!cap.completed_owner_control_ready(wall, Some(30_020), 1, 63, true, true));
}
#[test]
fn same_ack_for_multiowner_receipt_tail_is_charged_and_duplicates_eventually_send() {
    let (mut cap, wall) = owner();
    assert!(cap.ready_for_receipt(wall, Some(30_020), 7, 63));
    cap.committed_receipt(wall, Some(30_020), 7, 63, 63, true);
    assert!(cap.close_packet_batch_for_contract(wall, Some(30_020), Some((7, true))));
    cap.allow_single_receipt_tail(7, 63);
    assert!(
        cap.ready_for_receipt(wall, Some(30_026), 7, 62),
        "another owner of same command"
    );
    assert!(cap.committed_receipt(wall, Some(30_026), 7, 62, 62, true));
    assert_eq!(cap.next_air_virtual_ms(), Some(30_841));
    assert!(!cap.ready_for_receipt(wall, Some(30_027), 7, 62));
    assert!(
        cap.ready_for_receipt(wall, Some(30_841), 7, 62),
        "late duplicate is paced, never dropped"
    );
}
#[test]
fn positive_partial_spends_owner_zero_refusal_does_not_refund_or_reissue_it() {
    let (mut cap, wall) = owner();
    assert!(!cap.committed_command(wall, Some(30_020), (1, 55), true, 0, false));
    assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
    cap.committed_command(wall, Some(30_020), (1, 55), true, 1, false);
    assert!(!cap.ready_for_command(wall, Some(30_020), 2, 55, true));
    assert!(!cap.completed_ordinary_owner);
    assert_eq!(cap.next_air_virtual_ms(), Some(30_608));
}
#[test]
fn share_domain_backwards_and_overflow_do_not_mint_owner_credit() {
    let (mut cap, wall) = owner();
    assert!(!cap.completed_owner_control_ready(wall, Some(29_928), 1, 55, true, false));
    cap.apply_recovery_share(None, wall, None);
    assert!(!cap.completed_ordinary_owner);
    assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, true));
    let (mut cap, wall) = owner();
    cap.apply_recovery_share(Some(10), wall, Some(30_020));
    assert!(!cap.completed_ordinary_owner);
    let mut cap = Capacity::new(32_000, 15, 16);
    cap.committed(wall, Some(u64::MAX - 20), 374);
    cap.certify_completed_ordinary_owner(374, true);
    assert!(
        !cap.completed_ordinary_owner,
        "saturated deadline cannot certify full owner cost"
    );
    let mut cap = Capacity::new(32_000, 15, 16);
    cap.committed(wall, Some(0), usize::from(u16::MAX) + 1);
    cap.certify_completed_ordinary_owner(usize::from(u16::MAX) + 1, true);
    assert!(
        !cap.completed_ordinary_owner,
        "unrepresentable size stays on old path"
    );
}
