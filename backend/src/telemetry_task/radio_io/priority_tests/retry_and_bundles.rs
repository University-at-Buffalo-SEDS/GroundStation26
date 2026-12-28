//! Retry queues, bundles, command batches and command pairs.

use super::*;

#[test]
fn retry_queue_allocation_identity_survives_backlog_requeue_and_releases_exact_budget() {
    use crate::comms::retry_tracker_tests::Fixture;
    use sedsnet::router::WriteStart;
    let fixture = Fixture::new(false);
    let first = fixture.publish(1);
    first.admit().unwrap();
    assert_eq!(first.try_start(), WriteStart::Ready);
    first.report_drained().unwrap();
    let retry = fixture.retry();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let activity = TransportTxActivity::default();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    activity
        .try_enqueue(|| budget.try_send_leased(&sender, 255, retry.clone()))
        .unwrap();
    let (priority, bytes) = receiver.try_recv().unwrap();
    assert!(
        budget.write_lease(&bytes.clone()).is_none(),
        "equal bytes are not the accepted owner"
    );
    assert!(budget.write_lease(&bytes).is_some());
    let mut backlog = WireBacklog::new(true);
    backlog.push(priority, bytes, false);
    let baseline = backlog.selection_state();
    let selected = backlog.pop().unwrap();
    let identity = selected.1.as_ptr();
    backlog.restore_selected((0, false, 0, 0, None), selected, None);
    let selected = backlog.pop().unwrap();
    assert_eq!(
        selected.1.as_ptr(),
        identity,
        "failed write requeue keeps allocation"
    );
    backlog.restore_selected(baseline, selected, None);
    fixture.finish(first.bytes());
    backlog.prune_retired(&budget, Some(&activity));
    assert_eq!(
        backlog.selection_state(),
        baseline,
        "retirement cannot invent physical service or cross a metadata barrier"
    );
    assert!(backlog.pop().is_none());
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_ordinary.load(Ordering::Acquire), 0);
    assert!(budget.write_leases.lock().unwrap().is_empty());
    assert!(budget.pending_commands.lock().unwrap().is_empty());
    assert!(!activity.has_pending());
    backlog.prune_retired(&budget, Some(&activity));
    assert_eq!(
        budget.pending.load(Ordering::Acquire),
        0,
        "pruning releases once"
    );
}
#[test]
fn retained_retry_prunes_only_unstarted_sdk_retirement_after_selection_race() {
    use crate::comms::retry_tracker_tests::Fixture;
    use sedsnet::router::WriteStart;
    for started in [false, true] {
        let fixture = Fixture::new(false);
        let first = fixture.publish(1);
        first.admit().unwrap();
        assert_eq!(first.try_start(), WriteStart::Ready);
        first.report_drained().unwrap();
        let retry = fixture.retry();
        let budget = TxQueueBudget::new_radio(2048, 256);
        let activity = TransportTxActivity::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        activity
            .try_enqueue(|| budget.try_send_leased(&sender, 255, retry.clone()))
            .unwrap();
        let (priority, bytes) = receiver.try_recv().unwrap();
        let mut backlog = WireBacklog::new(true);
        backlog.push(priority, bytes, false);
        backlog.prune_retired(&budget, Some(&activity));
        let selected = backlog.pop().unwrap();
        if started {
            assert_eq!(retry.try_start(), WriteStart::Ready);
        }
        fixture.finish(first.bytes());
        if !started {
            assert_eq!(
                retry.try_start(),
                WriteStart::Retired,
                "actual SDK retirement occurs after prune, before physical start"
            );
        }
        let mut held = retained_write_retries::Retained::default();
        held.hold_new(selected.0, selected.1).unwrap();
        held.retain(|frame| {
            !discard_retired_write(Some(&budget), Some(&activity), frame.priority, &frame.bytes)
        });
        assert_eq!(
            held.blocked(),
            started,
            "only never-started SDK-retired owner is discardable"
        );
        assert_eq!(activity.has_pending(), started);
        if started {
            let frame = held.take().unwrap();
            assert!(budget.pending.load(Ordering::Acquire) > 0);
            budget.complete(frame.priority, &frame.bytes);
            activity.complete();
        }
        assert_eq!(budget.pending.load(Ordering::Acquire), 0);
        assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
        assert!(!activity.has_pending());
    }
}
#[test]
fn retry_queue_closed_channel_and_priority_remap_leave_no_owner_record() {
    use crate::comms::retry_tracker_tests::Fixture;
    let fixture = Fixture::new(false);
    let first = fixture.publish(1);
    let budget = TxQueueBudget::new_radio(2048, 256);
    let activity = TransportTxActivity::default();
    let (sender, receiver) = mpsc::unbounded_channel();
    drop(receiver);
    assert!(
        activity
            .try_enqueue(|| budget.try_send_leased(&sender, 255, first.clone()))
            .is_err()
    );
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert!(budget.write_leases.lock().unwrap().is_empty());
    assert!(budget.pending_commands.lock().unwrap().is_empty());
    assert!(!activity.has_pending());
    let (sender, mut receiver) = mpsc::unbounded_channel();
    assert_eq!(
        first.try_start(),
        sedsnet::router::WriteStart::PendingAdmission,
        "failed queue acceptance cannot admit an SDK offer"
    );
    activity
        .try_enqueue(|| budget.try_send_leased(&sender, 255, first))
        .unwrap();
    let (priority, bytes) = receiver.try_recv().unwrap();
    assert_eq!(priority, radio_transport_priority(255, &bytes));
    assert!(budget.write_lease(&bytes).is_some());
    budget.complete(priority, &bytes);
    activity.complete();
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert!(budget.write_leases.lock().unwrap().is_empty());
    assert!(!activity.has_pending());
}
#[test]
fn retry_queue_failed_then_late_acceptance_cannot_inherit_old_admission() {
    use crate::comms::retry_tracker_tests::Fixture;
    use sedsnet::router::WriteStart;
    let fixture = Fixture::new(false);
    let first = fixture.publish(1);
    first.admit().unwrap();
    assert_eq!(first.try_start(), WriteStart::Ready);
    first.report_drained().unwrap();
    let retry = fixture.retry();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (closed, receiver) = mpsc::unbounded_channel();
    drop(receiver);
    assert!(budget.try_send_leased(&closed, 255, retry.clone()).is_err());
    assert_eq!(retry.try_start(), WriteStart::PendingAdmission);
    fixture.finish(first.bytes());
    let (sender, mut receiver) = mpsc::unbounded_channel();
    budget.try_send_leased(&sender, 255, retry.clone()).unwrap();
    let (priority, bytes) = receiver.try_recv().unwrap();
    assert!(
        !retry.discard_if_retired(),
        "accepted after ACK cutoff must remain a real queued owner"
    );
    assert_eq!(retry.try_start(), WriteStart::Ready);
    budget.complete(priority, &bytes);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn ordered_and_piggyback_controls_keep_individual_admissions() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        1,
        Arc::from([1u8]),
    )
    .unwrap();
    let normal = serialize::pack_packet(&packet);
    assert!(crate::comms::is_radio_batch_command(255, &normal));
    for header in [
        serialize::ReliableHeader {
            flags: 0,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNORDERED,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
            seq: 0,
            ack: 11,
        },
    ] {
        let bytes = serialize::pack_packet_with_reliable(&packet, header);
        assert_eq!(
            serialize::peek_frame_info(&bytes).unwrap().reliable,
            Some(header)
        );
        assert!(serialize::unpack_packet(&bytes).is_ok());
        assert!(
            !crate::comms::is_radio_batch_command(255, &bytes),
            "sequenced or piggyback receipt header must not share command admission: {header:?}"
        );
        let budget = TxQueueBudget::new(2048);
        let (tx, mut rx) = mpsc::unbounded_channel();
        for _ in 0..2 {
            budget.try_send(&tx, 255, &bytes).unwrap();
        }
        for _ in 0..2 {
            let (priority, bytes) = rx.try_recv().unwrap();
            budget.complete(priority, &bytes);
        }
        assert!(rx.try_recv().is_err());
        assert!(budget.pending_commands.lock().unwrap().is_empty());
    }
}
pub(super) struct BatchTestComms;
impl CommsDevice for BatchTestComms {
    fn command_batch_frame_len(&self, priority: u8, payload: &[u8]) -> Option<usize> {
        crate::comms::is_radio_batch_command(priority, payload).then_some(payload.len() + 12)
    }
    fn send_data(&mut self, _: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        unreachable!()
    }
}
/// The real bundle eligibility of a raw UART radio link, over a fake device.
pub(super) struct BundleTestComms;
impl CommsDevice for BundleTestComms {
    fn bundle_frame_len(
        &self,
        priority: u8,
        payload: &[u8],
        first: Option<(u8, &[u8])>,
    ) -> Option<usize> {
        let class = crate::comms::radio_bundle_class(priority, payload)?;
        if let Some((p, f)) = first
            && crate::comms::radio_bundle_class(p, f) != Some(class)
        {
            return None;
        }
        Some(payload.len())
    }
    fn send_data(&mut self, _: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        unreachable!()
    }
}
pub(super) fn bundle_test_frame(name: &str, endpoint: &str, ts: u64, payload: &[u8]) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint(endpoint)],
            "GS",
            ts,
            Arc::from(payload),
        )
        .unwrap(),
    )
    .to_vec()
}
/// T30 fullnet, Abort cycle 0: a BOARD_RECOVERY_REQUEST queued before the
/// Abort was held at control capacity at the head of the 255 lane, and the
/// Abort's FLIGHT_STATE=15 waited behind it for 343 ms. After its ABORT,
/// FLIGHT_STATE=15 is next, ahead of every other control.
#[test]
fn an_aborts_flight_state_goes_right_behind_its_abort() {
    let query = bundle_test_frame("BOARD_RECOVERY_REQUEST", "GROUND_STATION", 1, &[0u8; 32]);
    let abort = bundle_test_frame("ABORT", "ABORT", 2, b"SEDS_MANUAL_ABORT_V1:K");
    let aborted = bundle_test_frame("FLIGHT_STATE", "FLIGHT_STATE", 2, &[15]);
    let idle = bundle_test_frame("FLIGHT_STATE", "FLIGHT_STATE", 3, &[1]);
    assert!(crate::comms::is_abort_flight_state(&aborted));
    assert!(!crate::comms::is_abort_flight_state(&idle));
    for flight_state_first in [false, true] {
        for critical in [false, true] {
            let mut backlog = WireBacklog::new(true);
            backlog.push(255, query.clone(), false);
            if flight_state_first {
                backlog.push(255, aborted.clone(), false);
                backlog.push(255, abort.clone(), false);
            } else {
                backlog.push(255, abort.clone(), false);
                backlog.push(255, aborted.clone(), false);
            }
            let pop = |backlog: &mut WireBacklog| {
                if critical {
                    backlog.pop_critical()
                } else {
                    backlog.pop()
                }
                .unwrap()
                .1
            };
            assert_eq!(
                pop(&mut backlog),
                abort,
                "ABORT first (critical={critical})"
            );
            assert_eq!(
                pop(&mut backlog),
                aborted,
                "FLIGHT_STATE=15 right behind its ABORT (critical={critical}, state first={flight_state_first})"
            );
            assert_eq!(pop(&mut backlog), query);
        }
    }
    // Another FLIGHT_STATE keeps its place in the operator commands.
    let mut backlog = WireBacklog::new(true);
    backlog.push(255, query.clone(), false);
    backlog.push(255, idle.clone(), false);
    assert_eq!(backlog.pop_critical().unwrap().1, query);
}
/// A bundle takes only what the backlog would send next anyway, in its
/// own order, and stops at the first frame that may not join: an ABORT
/// (or anything more urgent) is never passed or swallowed.
#[test]
fn bundle_followers_keep_backlog_order_and_stop_before_an_abort() {
    let a = bundle_test_frame("HEARTBEAT", "HEART_BEAT", 1, &[]);
    let b = bundle_test_frame("HEARTBEAT", "HEART_BEAT", 2, &[]);
    let abort = bundle_test_frame("ABORT", "ABORT", 3, b"SEDS_MANUAL_ABORT_V1:K");
    let c = bundle_test_frame("HEARTBEAT", "HEART_BEAT", 4, &[]);
    assert!(
        crate::comms::radio_bundle_class(255, &abort).is_none(),
        "ABORT never joins a bundle"
    );
    let mut backlog = WireBacklog::new(true);
    for frame in [&a, &b, &abort, &c] {
        backlog.push(255, frame.clone(), false);
    }
    let (p, first) = backlog.pop().unwrap();
    let followers = backlog.bundle_followers(&BundleTestComms, (p, &first));
    let mut sent: Vec<Vec<u8>> = vec![first];
    sent.extend(followers.into_iter().map(|(_, f)| f));
    let mut rest = Vec::new();
    while let Some((_, f)) = backlog.pop() {
        rest.push(f);
    }
    // The backlog takes the ABORT before anything else (f37b742): it
    // leaves alone, never inside a bundle; the bundle that follows is the
    // rest, in order.
    let mut order = sent.clone();
    order.extend(rest.iter().cloned());
    assert_eq!(sent, vec![abort.clone()], "the ABORT goes first and alone");
    assert!(!rest.contains(&abort));
    assert_eq!(order.len(), 4);
}
#[test]
fn a_heartbeat_is_dropped_only_beside_other_traffic_and_within_the_gap() {
    let hb = bundle_test_frame("HEARTBEAT", "HEART_BEAT", 1, &[]);
    let gps = bundle_test_frame("GPS_DATA", "FLIGHT_CONTROLLER", 2, &[0; 12]);
    let gap = RADIO_HEARTBEAT_MAX_GAP_MS;
    // FC's GND_TIMEOUT (3000 ms) must hold two consecutive radio losses.
    assert!(3 * gap <= 3000);
    assert_eq!(
        radio_heartbeats_to_drop(&[&hb, &gps], Some(gap - 1)),
        vec![0]
    );
    assert_eq!(radio_heartbeats_to_drop(&[&gps, &hb], Some(0)), vec![1]);
    assert!(
        radio_heartbeats_to_drop(&[&gps, &hb], Some(gap)).is_empty(),
        "the gap is never exceeded"
    );
    assert!(
        radio_heartbeats_to_drop(&[&gps, &hb], None).is_empty(),
        "the first one always goes"
    );
    assert!(
        radio_heartbeats_to_drop(&[&hb], Some(0)).is_empty(),
        "never the write's only content"
    );
    assert!(radio_heartbeats_to_drop(&[&hb, &hb], Some(0)).is_empty());
}
#[test]
fn bundle_followers_respect_the_size_and_class_limits() {
    let mut backlog = WireBacklog::new(true);
    let frames: Vec<Vec<u8>> = (0..40u64)
        .map(|i| bundle_test_frame("HEARTBEAT", "HEART_BEAT", i, &[]))
        .collect();
    for frame in &frames {
        backlog.push(255, frame.clone(), false);
    }
    let (p, first) = backlog.pop().unwrap();
    let followers = backlog.bundle_followers(&BundleTestComms, (p, &first));
    let bytes: usize = first.len() + followers.iter().map(|(_, f)| f.len()).sum::<usize>();
    assert!(!followers.is_empty());
    assert!(bytes <= crate::comms::RADIO_BUNDLE_MAX_BYTES);
    assert!(followers.len() < crate::comms::RADIO_BUNDLE_MAX_FRAMES);
    let mut left = 0;
    while backlog.pop().is_some() {
        left += 1;
    }
    assert_eq!(
        left + followers.len() + 1,
        frames.len(),
        "nothing lost or duplicated"
    );
}
pub(super) fn batch_test_command(name: &str, payload: &[u8]) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            1,
            Arc::from(payload),
        )
        .unwrap(),
    )
    .to_vec()
}
#[test]
fn background_admission_keeps_channel_tail_and_active_control_charged() {
    crate::telemetry_schema::initialize().unwrap();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let mut backlog = WireBacklog::new(true);
    let payload = batch_test_command("AV_BAY_UNDERGLOW", &[1]);
    budget.try_send(&sender, 255, &payload).unwrap();
    assert!(
        !backlog.has_eligible_critical(),
        "actual accepted owner is still in the channel tail"
    );
    assert!(!backlog.background_admission_allowed(Some(&budget)));
    let mut no_refill_work = 0;
    assert!(backlog.refill(&mut receiver, &mut no_refill_work));
    assert!(
        !backlog.background_admission_allowed(Some(&budget)),
        "an exhausted bounded refill cannot hide accepted critical bytes"
    );
    let (priority, owner) = receiver.try_recv().unwrap();
    assert!(
        !backlog.background_admission_allowed(Some(&budget)),
        "popping an active owner does not complete it"
    );
    budget.complete(priority, &owner);
    assert!(
        backlog.background_admission_allowed(Some(&budget)),
        "finite completed cohort allows ordinary progress"
    );
    drop(receiver);
    assert!(budget.try_send(&sender, 255, &payload).is_err());
    assert!(
        backlog.background_admission_allowed(Some(&budget)),
        "closed-channel rollback cannot leave background permanently held"
    );
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
/// An ABORT and its FLIGHT_STATE=15 leave back to back: a
/// BOARD_RECOVERY_REQUEST queued ahead of them in the 255 lane (Abort-critical
/// during the readback since db3c280) is never written between them, on
/// either selection path, whichever lane the FLIGHT_STATE write sits in.
#[test]
fn nothing_is_written_between_an_abort_and_its_flight_state() {
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str, endpoint: &str, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                1,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let query = pack("BOARD_RECOVERY_REQUEST", "FLIGHT_CONTROLLER", &[0; 32]);
    let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:K");
    let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
    for state_priority in [255u8, 3] {
        for critical in [true, false] {
            let mut backlog = WireBacklog::new(true);
            backlog.push(255, query.clone(), false);
            backlog.push(255, abort.clone(), false);
            backlog.push(state_priority, aborted.clone(), false);
            let mut order = Vec::new();
            while let Some((_, bytes)) = if critical {
                backlog.pop_critical().or_else(|| backlog.pop())
            } else {
                backlog.pop()
            } {
                order.push(bytes);
            }
            let at = |frame: &Vec<u8>| order.iter().position(|b| b == frame).unwrap();
            assert_eq!(
                at(&abort) + 1,
                at(&aborted),
                "FLIGHT_STATE=15 right after the ABORT (priority {state_priority}, critical {critical})"
            );
            assert!(
                at(&query) > at(&aborted),
                "the query after both (priority {state_priority}, critical {critical})"
            );
        }
    }
}
#[test]
fn batch_refill_catches_late_producer_without_waiting_or_exceeding_drain_budget() {
    let packets = ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"]
        .map(|name| batch_test_command(name, &[1]));
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let mut queue = WireBacklog::new(true);
    let mut remaining = 3;
    for packet in &packets[..2] {
        sender.send((255, packet.clone())).unwrap();
    }
    assert!(queue.refill(&mut receiver, &mut remaining));
    assert_eq!(remaining, 1);
    let before = queue.selection_state();
    let first = queue.pop().unwrap();
    let second = queue
        .batch_follower(&BatchTestComms, (first.0, &first.1))
        .unwrap();
    // Producer crosses the original drain/batch-selection boundary.
    sender.send((255, packets[2].clone())).unwrap();
    sender.send((255, packets[0].clone())).unwrap();
    assert!(queue.refill(&mut receiver, &mut remaining));
    assert_eq!(remaining, 0);
    assert_eq!(
        receiver.len(),
        1,
        "refill must share the original drain bound"
    );
    let bytes = BatchTestComms
        .command_batch_frame_len(first.0, &first.1)
        .unwrap()
        + BatchTestComms
            .command_batch_frame_len(second.0, &second.1)
            .unwrap();
    let third = queue
        .batch_follower_after_bytes(&BatchTestComms, bytes)
        .unwrap();
    assert_eq!(third.1, packets[2]);
    queue.push(third.0, third.1, true);
    queue.restore_selected(before, first, Some(second));
    for packet in packets {
        assert_eq!(queue.pop().unwrap().1, packet);
    }
    assert!(queue.pop().is_none());
}
#[test]
fn three_command_batch_keeps_selection_and_retry_order() {
    let packets = ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"]
        .map(|name| batch_test_command(name, &[1]));
    let mut q = WireBacklog::new(true);
    for packet in &packets {
        q.push(255, packet.clone(), false);
    }
    let before = q.selection_state();
    let first = q.pop().unwrap();
    let second = q
        .batch_follower(&BatchTestComms, (first.0, &first.1))
        .unwrap();
    let bytes = BatchTestComms
        .command_batch_frame_len(first.0, &first.1)
        .unwrap()
        + BatchTestComms
            .command_batch_frame_len(second.0, &second.1)
            .unwrap();
    let third = q
        .batch_follower_after_bytes(&BatchTestComms, bytes)
        .unwrap();
    assert!(q.pop().is_none());
    // Any partial physical write retains all three original owners/IDs.
    q.push(third.0, third.1, true);
    q.restore_selected(before, first, Some(second));
    assert_eq!(q.selection_state(), before);
    for packet in packets {
        assert_eq!(q.pop().unwrap().1, packet);
    }
    assert!(q.pop().is_none());
}
#[test]
fn existing_worker_backlog_coavailable_commands_form_bounded_pair_without_waiting() {
    let first = batch_test_command("AV_BAY_UNDERGLOW", &[1]);
    let second = batch_test_command("FLIGHT_COMMAND", &[1]);
    let mut q = WireBacklog::new(true);
    q.push(255, first.clone(), false);
    q.push(255, second.clone(), false);
    let selected = q.pop().unwrap();
    assert_eq!(selected.1, first);
    assert_eq!(
        q.batch_follower(&BatchTestComms, (selected.0, &selected.1))
            .unwrap()
            .1,
        second
    );
    assert!(q.pop().is_none());
    assert!(
        q.batch_follower(&BatchTestComms, (selected.0, &selected.1))
            .is_none(),
        "never wait for future producer callbacks"
    );
}
#[test]
fn command_pair_does_not_bypass_metadata_fair_turn_or_consume_invalid_follower() {
    let command = batch_test_command("FLIGHT_COMMAND", &[1]);
    for follower in [
        b"\x61opaque".to_vec(),
        serialize::pack_packet(
            &Packet::new(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                Arc::from(1u64.to_le_bytes()),
            )
            .unwrap(),
        )
        .to_vec(),
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                &std::array::from_fn::<_, 32, _>(|i| {
                    sedsnet::config::DataEndpoint(u32::MAX - i as u32)
                }),
                "GS",
                1,
                Arc::from([1u8]),
            )
            .unwrap(),
        )
        .to_vec(),
        {
            let mut b = command.clone();
            *b.last_mut().unwrap() ^= 1;
            b
        },
    ] {
        let mut q = WireBacklog::new(true);
        q.push(255, command.clone(), false);
        q.push(255, follower.clone(), false);
        let first = q.pop().unwrap();
        let counters = q.selection_state();
        assert!(
            q.batch_follower(&BatchTestComms, (first.0, &first.1))
                .is_none()
        );
        assert_eq!(q.selection_state(), counters);
        assert_eq!(q.pop().unwrap().1, follower);
    }
    let mut q = WireBacklog::new(true);
    q.push(255, command.clone(), false);
    q.push(255, command.clone(), false);
    q.push(253, b"\x61metadata".to_vec(), false);
    q.control_bytes = MAX_CONTROL_BYTES - 1;
    let first = q.pop().unwrap();
    assert!(q.control_bytes >= MAX_CONTROL_BYTES);
    assert!(
        q.batch_follower(&BatchTestComms, (first.0, &first.1))
            .is_none()
    );
    assert_eq!(q.pop().unwrap().1, b"\x61metadata");
    assert_eq!(q.pop().unwrap().1, command);
}
#[test]
fn already_owned_triad_finishes_one_bounded_packet_before_receipt_turn() {
    let commands = ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"]
        .map(|name| batch_test_command(name, &[1]));
    let receipt = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            1,
            Arc::from(42_u64.to_le_bytes()),
        )
        .unwrap(),
    )
    .to_vec();
    let mut q = WireBacklog::new(true);
    for command in &commands {
        q.push(255, command.clone(), false);
    }
    q.push(255, receipt.clone(), false);
    q.application_bytes = 256 - commands[0].len() - commands[1].len();
    let first = q.pop().unwrap();
    let second = q
        .batch_follower(&BatchTestComms, (first.0, &first.1))
        .unwrap();
    let bytes = first.1.len() + second.1.len() + 24;
    let third = q
        .batch_tail_follower_after_bytes(&BatchTestComms, bytes)
        .expect("fresh third command must finish the existing <=192B batch");
    assert_eq!(third.1, commands[2]);
    assert!(bytes + third.1.len() + 12 <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES);
    assert_eq!(
        q.pop().unwrap().1,
        receipt,
        "receipt gets the immediate next service turn"
    );
    assert!(q.pop().is_none());
}
#[test]
fn triad_tail_does_not_bypass_metadata_or_enlarge_byte_budget() {
    let command = batch_test_command("FLIGHT_BUZZER", &[1]);
    let receipt = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            1,
            Arc::from(42_u64.to_le_bytes()),
        )
        .unwrap(),
    )
    .to_vec();
    let mut q = WireBacklog::new(true);
    q.push(255, command.clone(), false);
    q.push(255, receipt.clone(), false);
    q.application_bytes = 256;
    let state = q.selection_state();
    assert!(
        q.batch_tail_follower_after_bytes(
            &BatchTestComms,
            crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES
        )
        .is_none()
    );
    assert_eq!(q.selection_state(), state);
    q.push(253, b"\x61owned".to_vec(), false);
    q.control_bytes = MAX_CONTROL_BYTES;
    let state = q.selection_state();
    assert!(
        q.batch_tail_follower_after_bytes(&BatchTestComms, 100)
            .is_none()
    );
    assert_eq!(q.selection_state(), state);
    assert_eq!(q.pop().unwrap().1, b"\x61owned");
    assert_eq!(q.pop().unwrap().1, receipt);
    assert_eq!(q.pop().unwrap().1, command);
}
#[test]
fn failed_command_pair_restores_both_original_owners_and_fairness_checkpoint() {
    let a = batch_test_command("AV_BAY_UNDERGLOW", &[1]);
    let b = batch_test_command("FLIGHT_COMMAND", &[1]);
    let mut q = WireBacklog::new(true);
    q.push(255, a.clone(), false);
    q.push(255, b.clone(), false);
    let before = q.selection_state();
    let first = q.pop().unwrap();
    let second = q.batch_follower(&BatchTestComms, (first.0, &first.1));
    assert!(second.is_some());
    q.restore_selected(before, first, second);
    assert_eq!(q.selection_state(), before);
    assert_eq!(q.pop().unwrap().1, a);
    assert_eq!(q.pop().unwrap().1, b);
    assert!(q.pop().is_none());
}
#[test]
fn continuous_command_pairs_preserve_existing_metadata_service_turn() {
    let command = batch_test_command("FLIGHT_COMMAND", &[1]);
    let mut q = WireBacklog::new(true);
    let mut metadata = 0;
    let mut commands = 0;
    let mut since_metadata = 0;
    for _ in 0..1000 {
        while q.priorities.values().map(VecDeque::len).sum::<usize>() < 4 {
            q.push(255, command.clone(), false);
        }
        if q.ordered.is_empty() {
            q.push(253, b"\x61owned".to_vec(), false);
        }
        let first = q.pop().unwrap();
        if sedsnet::side_peek::is_side_transport_frame(&first.1) {
            metadata += 1;
            since_metadata = 0;
        } else {
            since_metadata += first.1.len();
            commands += 1;
            if let Some(second) = q.batch_follower(&BatchTestComms, (first.0, &first.1)) {
                since_metadata += second.1.len();
                commands += 1;
            }
            assert!(
                since_metadata <= MAX_CONTROL_BYTES + command.len(),
                "batch cannot add an extra command after the existing fair turn becomes due"
            );
        }
    }
    assert!(commands > 1000 && metadata > 20);
}
/// A heartbeat may go ahead of waiting receipts once a second. When the
/// writer selects it and then puts it back (no byte credit, a failed write),
/// that turn was not used: the heartbeat still goes ahead next time.
#[test]
fn a_heartbeat_put_back_keeps_its_once_a_second_turn_ahead_of_receipts() {
    let heartbeat = crate::side_frame_test_support::side_frame(2, &[0, 3, 1, 2, 3]);
    let receipt = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            1,
            Arc::from(1u64.to_le_bytes()),
        )
        .unwrap(),
    )
    .to_vec();
    set_test_station_clock(Some(10_000));
    let mut q = WireBacklog::new(true);
    q.push(255, receipt.clone(), false);
    q.push(LIVENESS_PRIORITY, heartbeat.clone(), false);
    let before = q.selection_state();
    let selected = q.pop().unwrap();
    assert_eq!(
        selected.1, heartbeat,
        "the heartbeat's turn ahead of the receipt"
    );
    q.restore_selected(before, selected, None);
    assert_eq!(q.selection_state(), before, "the put-back undoes the turn");
    set_test_station_clock(Some(10_200));
    assert_eq!(
        q.pop().unwrap().1,
        heartbeat,
        "still ahead of the receipt after the put-back"
    );
    // Now used: within the second, the next heartbeat waits behind receipts.
    q.push(LIVENESS_PRIORITY, heartbeat.clone(), false);
    set_test_station_clock(Some(10_500));
    assert_eq!(q.pop().unwrap().1, receipt);
    assert_eq!(q.pop().unwrap().1, heartbeat);
    set_test_station_clock(None);
}
