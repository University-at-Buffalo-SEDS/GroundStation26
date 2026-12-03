use super::*;
fn context(mesh: u64, epoch: u64) -> Context {
    Context {
        mesh_ms: mesh,
        continuous_ms: Some(epoch + mesh),
        session: Some(42),
        sequence: 0,
        peer_fresh: true,
    }
}
fn payload() -> Vec<u8> {
    (0..363).map(|i| (i % 251) as u8).collect()
}
/// Bench 2026-11-11: signed mode and clock messages (250-400 B) took a
/// probe, an offer and up to six 92 B fragments on a nearly full channel
/// and rarely completed. In production they go whole; only larger
/// messages negotiate, with the unchanged 92 B protocol.
#[test]
fn messages_up_to_whole_max_go_whole_without_a_handshake() {
    use_production_whole_max_for_test();
    let mut sender = State::new(false);
    for len in [100, 363, WHOLE_MAX - OUTER] {
        let data = vec![7u8; len];
        assert_eq!(
            sender.admit(
                &data,
                OwnerId::of(&data),
                0,
                30_000,
                context(0, 1_000_000),
                480,
                1400
            ),
            Admission::Legacy,
            "{len} B"
        );
        assert!(
            !sender.owns(OwnerId::of(&data)),
            "no framing owner, no probe"
        );
    }
    let large = vec![7u8; WHOLE_MAX - OUTER + 1];
    assert_eq!(
        sender.admit(
            &large,
            OwnerId::of(&large),
            0,
            30_000,
            context(0, 1_000_000),
            4_800,
            14_000
        ),
        Admission::Fragmented
    );
    // The wire protocol a mixed-build peer sees is unchanged.
    let p = sender
        .physical(&large, OwnerId::of(&large), context(1, 1_000_000))
        .unwrap();
    assert_eq!(p.action, Action::Probe);
    assert_eq!((p.body.len(), p.body[44]), (47, QUANTUM as u8));
}
fn negotiated() -> (State, State, Vec<u8>) {
    let mut sender = State::new(true);
    let mut receiver = State::new(false);
    let data = payload();
    assert_eq!(
        sender.admit(
            &data,
            OwnerId::of(&data),
            0,
            30_000,
            context(0, 1000000),
            480,
            1400
        ),
        Admission::Fragmented
    );
    let probe = sender
        .physical(&data, OwnerId::of(&data), context(0, 1000000))
        .unwrap();
    assert_eq!(probe.action, Action::Probe);
    assert_eq!(probe.body.len(), 47);
    sender.complete_physical(OwnerId::of(&data), probe.action, true, context(0, 1000000));
    let offer = receiver
        .incoming(&probe.body, context(10, 9000000), 0, 60000)
        .reply
        .unwrap();
    assert_eq!(offer.len(), 45);
    sender.incoming(&offer, context(20, 1000000), 0, 60000);
    (sender, receiver, data)
}
#[test]
fn exact_opaque_bytes_complete_once_without_cross_epoch_comparisons() {
    let (mut sender, mut receiver, data) = negotiated();
    let mut output = None;
    let mut count = 0;
    for now in 30..40 {
        let Some(p) = sender.physical(&data, OwnerId::of(&data), context(now, 1000000)) else {
            break;
        };
        assert!(wrap(&p.body).len() + 4 <= QUANTUM);
        let result = receiver.incoming(&p.body, context(now + 1, 9000000), 0, 60000);
        if result.complete.is_some() {
            assert!(output.is_none());
            output = result.complete;
        }
        count += 1;
        if sender.complete_physical(OwnerId::of(&data), p.action, true, context(now, 1000000)) {
            sender.retire(OwnerId::of(&data));
            break;
        }
    }
    assert_eq!(count, 6);
    assert_eq!(output, Some(data));
    assert_eq!(receiver.rx_slots(), 0);
    assert_eq!(receiver.counters.completed, 1);
}
#[test]
fn duplicate_and_reordered_fragments_preserve_one_exact_message() {
    let (mut sender, mut receiver, data) = negotiated();
    let mut pieces = Vec::new();
    for now in 30..40 {
        let p = sender
            .physical(&data, OwnerId::of(&data), context(now, 1000000))
            .unwrap();
        pieces.push(p.body);
        if sender.complete_physical(OwnerId::of(&data), p.action, true, context(now, 1000000)) {
            break;
        }
    }
    assert!(
        receiver
            .incoming(&pieces[2], context(50, 9000000), 0, 60000)
            .complete
            .is_none()
    );
    assert!(
        receiver
            .incoming(&pieces[2], context(51, 9000000), 0, 60000)
            .complete
            .is_none()
    );
    let mut output = None;
    for (step, p) in pieces.iter().rev().enumerate() {
        if let Some(v) = receiver
            .incoming(p, context(60 + step as u64, 9000000), 0, 60000)
            .complete
        {
            output = Some(v);
        }
    }
    assert_eq!(output, Some(data));
    assert_eq!(receiver.counters.completed, 1);
}
#[test]
fn probes_retry_identically_once_without_extending_original_deadline() {
    let mut sender = State::new(true);
    let data = payload();
    assert_eq!(
        sender.admit(
            &data,
            OwnerId::of(&data),
            0,
            5000,
            context(0, 1000000),
            480,
            1400
        ),
        Admission::Fragmented
    );
    let first = sender
        .physical(&data, OwnerId::of(&data), context(0, 1000000))
        .unwrap();
    sender.complete_physical(OwnerId::of(&data), first.action, true, context(0, 1000000));
    assert!(
        sender
            .physical(&data, OwnerId::of(&data), context(374, 1000000))
            .is_none()
    );
    let second = sender
        .physical(&data, OwnerId::of(&data), context(375, 1000000))
        .unwrap();
    assert_eq!(first.body, second.body);
    sender.complete_physical(
        OwnerId::of(&data),
        second.action,
        true,
        context(375, 1000000),
    );
    assert!(
        sender
            .physical(&data, OwnerId::of(&data), context(749, 1000000))
            .is_none()
    );
    assert_eq!(
        sender
            .physical(&data, OwnerId::of(&data), context(750, 1000000))
            .unwrap()
            .action,
        Action::Legacy
    );
    assert_eq!(sender.tx.as_ref().unwrap().deadline_continuous, 1005000);
    sender.retire(OwnerId::of(&data));
    assert_eq!(
        sender.admit(
            &data,
            OwnerId::of(&data),
            751,
            5000,
            context(751, 1000000),
            480,
            1400
        ),
        Admission::Legacy
    );
}
#[test]
fn full_inbox_and_memory_refuse_before_payload_allocation() {
    let mut s = State::new(true);
    let mut r = State::new(false);
    let data = payload();
    s.admit(
        &data,
        OwnerId::of(&data),
        0,
        5000,
        context(0, 1000000),
        480,
        1400,
    );
    let p = s
        .physical(&data, OwnerId::of(&data), context(0, 1000000))
        .unwrap();
    assert!(
        r.incoming(&p.body, context(1, 9000000), 4, 60000)
            .reply
            .is_none()
    );
    assert_eq!(r.rx_slots(), 0);
    assert!(
        r.incoming(&p.body, context(2, 9000000), 0, 1)
            .reply
            .is_none()
    );
    assert_eq!(r.rx_slots(), 0);
}
#[test]
fn partial_error_retries_same_fragment_without_cursor_advance() {
    let (mut s, _r, data) = negotiated();
    let p = s
        .physical(&data, OwnerId::of(&data), context(30, 1000000))
        .unwrap();
    s.note_accepted_prefix(OwnerId::of(&data), 7, p.action);
    assert!(!s.complete_physical(OwnerId::of(&data), p.action, false, context(30, 1000000)));
    let retry = s
        .physical(&data, OwnerId::of(&data), context(31, 1000000))
        .unwrap();
    assert_eq!(retry.body, p.body);
    assert_eq!(s.tx.as_ref().unwrap().next, 0);
    assert!(s.started(OwnerId::of(&data)));
}
#[test]
fn oversized_cost_remains_legacy_and_clock_keeps_original_thirty_seconds() {
    let mut s = State::new(true);
    assert!(State::minimum_ms(MAX_INNER, 480, 1400).unwrap() > 5000);
    assert_eq!(
        s.admit(
            &vec![0; MAX_INNER],
            OwnerId(1, MAX_INNER),
            0,
            5000,
            context(0, 1000000),
            480,
            1400
        ),
        Admission::Legacy
    );
    let data = payload();
    assert_eq!(
        s.admit(
            &data,
            OwnerId::of(&data),
            1,
            30000,
            context(1, 1000000),
            480,
            1400
        ),
        Admission::Fragmented
    );
    assert_eq!(s.tx.as_ref().unwrap().deadline_continuous, 1030001);
    assert_eq!(s.tx.as_ref().unwrap().context_expires, 1005001);
}
#[test]
fn wrong_direction_and_session_do_not_allocate_or_grant_freshness() {
    let mut s = State::new(true);
    let mut wrong = State::new(true);
    let data = payload();
    s.admit(
        &data,
        OwnerId::of(&data),
        0,
        5000,
        context(0, 1000000),
        480,
        1400,
    );
    let p = s
        .physical(&data, OwnerId::of(&data), context(0, 1000000))
        .unwrap();
    assert!(
        wrong
            .incoming(&p.body, context(1, 9000000), 0, 60000)
            .reply
            .is_none()
    );
    assert_eq!(wrong.rx_slots(), 0);
    let mut c = context(2, 9000000);
    c.session = Some(43);
    let mut r = State::new(false);
    assert!(r.incoming(&p.body, c, 0, 60000).reply.is_none());
    assert_eq!(r.rx_slots(), 0);
}
#[test]
fn receiver_expiry_is_fixed_and_clock_discontinuity_fails_closed() {
    let (mut s, mut r, data) = negotiated();
    let p = s
        .physical(&data, OwnerId::of(&data), context(30, 1000000))
        .unwrap();
    assert!(
        r.incoming(&p.body, context(31, 9000000), 0, 60000)
            .complete
            .is_none()
    );
    let expiry = r.rx[0].expires;
    r.incoming(&p.body, context(1000, 9000000), 0, 60000);
    assert_eq!(r.rx[0].expires, expiry);
    r.observe(context(5010, 9000000));
    assert_eq!(r.rx_slots(), 0);
    let mut c = context(32, 1000000);
    c.continuous_ms = Some(1001032);
    assert!(!s.observe(c));
    assert!(s.failed(OwnerId::of(&data), c.continuous_ms));
}
#[test]
fn simultaneous_identical_and_distinct_parents_cannot_alias_active_owner() {
    let mut s = State::new(true);
    let first = payload();
    let identical = first.clone();
    let mut distinct = first.clone();
    distinct[0] ^= 1;
    let owner = OwnerId::of(&first);
    assert_ne!(owner, OwnerId::of(&identical));
    assert_eq!(
        s.admit(&first, owner, 100, 30000, context(100, 1000000), 480, 1400),
        Admission::Fragmented
    );
    let p = s.physical(&first, owner, context(100, 1000000)).unwrap();
    s.complete_physical(owner, p.action, true, context(100, 1000000));
    for other in [&identical, &distinct] {
        let wrong = OwnerId::of(other);
        assert_eq!(
            s.admit(other, wrong, 100, 30000, context(101, 1000000), 480, 1400),
            Admission::Busy
        );
        s.cancel_unadmitted(wrong);
        s.retire(wrong);
        s.note_accepted_prefix(wrong, 1, Action::Probe);
        assert!(!s.complete_physical(wrong, Action::Legacy, true, context(101, 1000000)));
        assert!(s.physical(other, wrong, context(101, 1000000)).is_none());
        assert!(s.owns(owner));
        assert!(!s.owns(wrong));
    }
    assert!(s.started(owner));
    assert_eq!(s.tx.as_ref().unwrap().probes_completed, 1);
}
#[test]
fn lost_offer_same_probe_retry_preserves_original_reservation_and_peak_budget() {
    let mut s = State::new(true);
    let mut r = State::new(false);
    let data = payload();
    s.admit(
        &data,
        OwnerId::of(&data),
        0,
        30000,
        context(0, 1000000),
        480,
        1400,
    );
    let p = s
        .physical(&data, OwnerId::of(&data), context(0, 1000000))
        .unwrap();
    s.complete_physical(OwnerId::of(&data), p.action, true, context(0, 1000000));
    let base = r.reserved_bytes();
    let lost = r
        .incoming(&p.body, context(1, 9000000), 0, 60000)
        .reply
        .unwrap();
    let reserved = r.reserved_bytes();
    let expires = r.rx[0].expires;
    assert_eq!(reserved - base, data.capacity() + lost.capacity());
    assert!(reserved >= std::mem::size_of::<State>() + 4 * QUANTUM + data.len() + lost.len());
    // The first OFFER is lost or rejected by Mesh admission. Same-byte
    // retry may reproduce it without a new context/expiry or extra payload.
    let retry = s
        .physical(&data, OwnerId::of(&data), context(375, 1000000))
        .unwrap();
    assert_eq!(retry.body, p.body);
    let accepted = r
        .incoming(&retry.body, context(376, 9000000), 0, 60000)
        .reply
        .unwrap();
    assert_eq!(accepted, lost);
    assert_eq!(r.rx_slots(), 1);
    assert_eq!(r.rx[0].expires, expires);
    assert_eq!(r.reserved_bytes(), reserved);
    s.incoming(&accepted, context(377, 1000000), 0, 60000);
    let mut complete = None;
    for t in 400..410 {
        let f = s
            .physical(&data, OwnerId::of(&data), context(t, 1000000))
            .unwrap();
        let result = r.incoming(&f.body, context(t, 9000000), 0, 60000);
        if result.complete.is_some() {
            complete = result.complete;
        }
        if s.complete_physical(OwnerId::of(&data), f.action, true, context(t, 1000000)) {
            break;
        }
    }
    assert_eq!(complete, Some(data));
    assert_eq!(r.rx_slots(), 0);
    assert_eq!(r.reserved_bytes(), base);
}
#[test]
fn corrupt_message_and_stale_offer_cannot_complete_or_resurrect_session() {
    let (mut s, mut r, data) = negotiated();
    let mut fragments = Vec::new();
    for t in 30..40 {
        let f = s
            .physical(&data, OwnerId::of(&data), context(t, 1000000))
            .unwrap();
        fragments.push(f.body);
        if s.complete_physical(OwnerId::of(&data), f.action, true, context(t, 1000000)) {
            break;
        }
    }
    fragments.last_mut().unwrap()[FRAGMENT_HEADER] ^= 1;
    for (t, f) in fragments.iter().enumerate() {
        assert!(
            r.incoming(f, context(100 + t as u64, 9000000), 0, 60000)
                .complete
                .is_none()
        );
    }
    assert_eq!(r.counters.completed, 0);
    assert_eq!(r.rx_slots(), 0);
    let mut changed = context(200, 1000000);
    changed.session = Some(99);
    assert!(!s.observe(changed));
    assert!(s.failed(OwnerId::of(&data), changed.continuous_ms));
}

#[test]
fn queue_wait_is_not_negotiation_age_and_parent_deadline_never_slides() {
    let mut s = State::new(true);
    let mut r = State::new(false);
    let data = payload();
    let owner = OwnerId::of(&data);
    assert_eq!(
        s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400),
        Admission::Fragmented
    );
    let p = s.physical(&data, owner, context(677, 1000000)).unwrap();
    assert_eq!(p.action, Action::Probe);
    assert_eq!(u16_at(&p.body, 45), Some(4323));
    s.note_accepted_prefix(owner, p.body.len(), p.action);
    s.note_counted_drain(owner, p.action, 1000683);
    s.complete_physical(owner, p.action, true, context(677, 1000000));
    let offer = r
        .incoming(&p.body, context(690, 9000000), 0, 60000)
        .reply
        .unwrap();
    s.incoming(&offer, context(966, 1000000), 0, 60000);
    assert!(s.tx.as_ref().unwrap().receiver.is_some());
    assert_eq!(s.tx.as_ref().unwrap().probe_completed_at, Some(1000683));
    assert_eq!(s.tx.as_ref().unwrap().deadline_continuous, 1005000);
    assert!(matches!(
        s.physical(&data, owner, context(967, 1000000))
            .unwrap()
            .action,
        Action::Fragment(0)
    ));
}
#[test]
fn partial_probe_freezes_bytes_without_arming_or_advancing_counter() {
    let mut s = State::new(true);
    let data = payload();
    let owner = OwnerId::of(&data);
    s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400);
    let first = s.physical(&data, owner, context(200, 1000000)).unwrap();
    s.note_accepted_prefix(owner, 7, Action::Probe);
    assert!(!s.complete_physical(owner, Action::Probe, false, context(200, 1000000)));
    let mut later = context(1000, 1000000);
    later.sequence = 2;
    let retry = s.physical(&data, owner, later).unwrap();
    assert_eq!(first.body, retry.body);
    assert_eq!(s.tx.as_ref().unwrap().probe_completed_at, None);
    assert_eq!(s.tx.as_ref().unwrap().probes_completed, 0);
    s.note_counted_drain(owner, Action::Probe, 1001010);
    s.complete_physical(owner, Action::Probe, true, later);
    assert_eq!(s.tx.as_ref().unwrap().probe_completed_at, Some(1001010));
    assert_eq!(s.tx.as_ref().unwrap().probes_completed, 1);
    assert_eq!(s.tx.as_ref().unwrap().deadline_continuous, 1005000);
}
#[test]
fn early_offer_cannot_activate_before_counted_drain_and_model_fence() {
    let mut s = State::new(true);
    let mut r = State::new(false);
    let data = payload();
    let owner = OwnerId::of(&data);
    s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400);
    let p = s.physical(&data, owner, context(0, 1000000)).unwrap();
    let offer = r
        .incoming(&p.body, context(1, 9000000), 0, 60000)
        .reply
        .unwrap();
    s.incoming(&offer, context(2, 1000000), 0, 60000);
    assert!(s.tx.as_ref().unwrap().receiver.is_none());
    assert!(s.tx.as_ref().unwrap().early_offer.is_some());
    let mut wrong = offer.clone();
    wrong[26] ^= 1;
    s.incoming(&wrong, context(3, 1000000), 0, 60000);
    assert_eq!(s.counters.rejected, 1);
    s.note_accepted_prefix(owner, 59, Action::Probe);
    s.note_counted_drain(owner, Action::Probe, 1000600);
    s.complete_physical(owner, Action::Probe, true, context(500, 1000000));
    s.observe(context(599, 1000000));
    assert!(s.tx.as_ref().unwrap().receiver.is_none());
    s.observe(context(600, 1000000));
    assert!(s.tx.as_ref().unwrap().receiver.is_some());
    assert_eq!(s.tx.as_ref().unwrap().probes_completed, 1);
}
#[test]
fn retry_and_unsupported_expiry_remain_fixed_from_first_complete_probe() {
    let mut s = State::new(true);
    let data = payload();
    let owner = OwnerId::of(&data);
    s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400);
    let p = s.physical(&data, owner, context(400, 1000000)).unwrap();
    s.note_counted_drain(owner, Action::Probe, 1000450);
    s.complete_physical(owner, Action::Probe, true, context(400, 1000000));
    assert!(s.physical(&data, owner, context(824, 1000000)).is_none());
    let retry = s.physical(&data, owner, context(825, 1000000)).unwrap();
    assert_eq!(p.body, retry.body);
    s.note_counted_drain(owner, Action::Probe, 1000830);
    s.complete_physical(owner, Action::Probe, true, context(825, 1000000));
    assert_eq!(s.tx.as_ref().unwrap().probe_completed_at, Some(1000450));
    assert_eq!(s.tx.as_ref().unwrap().probes_completed, 2);
    assert!(s.physical(&data, owner, context(1199, 1000000)).is_none());
    assert_eq!(
        s.physical(&data, owner, context(1200, 1000000))
            .unwrap()
            .action,
        Action::Legacy
    );
    assert_eq!(s.unsupported, Some((42, 1031200)));
    assert_eq!(s.tx.as_ref().unwrap().deadline_continuous, 1005000);
}
#[test]
fn stale_early_offer_wrong_drain_and_deadline_never_manufacture_completion() {
    let mut s = State::new(true);
    let mut r = State::new(false);
    let data = payload();
    let owner = OwnerId::of(&data);
    s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400);
    let p = s.physical(&data, owner, context(0, 1000000)).unwrap();
    let offer = r
        .incoming(&p.body, context(1, 9000000), 0, 60000)
        .reply
        .unwrap();
    s.incoming(&offer, context(2, 1000000), 0, 60000);
    s.note_counted_drain(owner, Action::Probe, 1000800);
    s.complete_physical(owner, Action::Probe, true, context(800, 1000000));
    assert!(s.tx.as_ref().unwrap().receiver.is_none());
    assert!(s.tx.as_ref().unwrap().early_offer.is_none());
    s.note_counted_drain(owner, Action::Fragment(0), 1000900);
    assert!(!s.complete_physical(owner, Action::Probe, true, context(900, 1000000)));
    assert!(s.failed(owner, Some(1000900)));
    s.retire(owner);
    s.admit(&data, owner, 1000, 5000, context(1000, 1000000), 480, 1400);
    s.note_counted_drain(owner, Action::Probe, 1006000);
    assert!(!s.complete_physical(owner, Action::Probe, true, context(5999, 1000000)));
    assert!(s.failed(owner, Some(1006000)));
}
#[test]
fn zero_prefix_can_refresh_probe_but_session_change_discards_early_candidate() {
    let mut s = State::new(true);
    let data = payload();
    let owner = OwnerId::of(&data);
    s.admit(&data, owner, 0, 5000, context(0, 1000000), 480, 1400);
    let p = s.physical(&data, owner, context(0, 1000000)).unwrap();
    s.note_accepted_prefix(owner, 0, Action::Probe);
    let mut c = context(600, 1000000);
    c.sequence = 1;
    let next = s.physical(&data, owner, c).unwrap();
    assert_ne!(p.body, next.body);
    assert_eq!(&p.body[10..26], &next.body[10..26]);
    assert_eq!(u16_at(&next.body, 45), Some(4400));
    c.session = Some(43);
    assert!(!s.observe(c));
    assert!(s.failed(owner, c.continuous_ms));
    assert!(s.physical(&data, owner, c).is_none());
}
