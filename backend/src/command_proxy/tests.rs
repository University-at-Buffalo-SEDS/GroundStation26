use super::*;
pub(super) fn fixtures() -> (
    crate::recording_export::tests::TestDirectory,
    Pairing,
    Pairing,
) {
    let root = crate::recording_export::tests::TestDirectory::new();
    std::fs::write(root.0.join("key"), [42u8; 32]).unwrap();
    let load = |id: &str, peer: &str, role: &str| {
        let path = root.0.join(format!("{id}.json"));
        std::fs::write(&path,serde_json::to_vec(&serde_json::json!({"version":1,"installation_id":"pad","station_id":id,"signing_seed_file":"key","peers":[{"id":peer,"role":role,"urls":[]}]})).unwrap()).unwrap();
        Pairing::from_file(&path).unwrap()
    };
    let primary = load("primary", "rrls", "rrls");
    let recovery = load("rrls", "primary", "primary");
    (root, primary, recovery)
}
pub(super) fn connected() -> (
    crate::recording_export::tests::TestDirectory,
    Pairing,
    Pairing,
    Runtime,
    Runtime,
    Transport,
    Transport,
) {
    let (root, p, r) = fixtures();
    let mut primary = Runtime::new(Role::Primary);
    let mut rr = Runtime::new(Role::Rrls);
    let pview = Transport {
        session: 7,
        sequence: 21,
    };
    let rview = Transport {
        session: 7,
        sequence: 20,
    };
    primary.connect(Some(pview));
    rr.connect(Some(rview));
    let query = rr.query(&r, rview).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pview, Mode::Hitl, &query).unwrap() else {
        panic!("capability reply")
    };
    let Received::Capability { boot, mode, .. } =
        rr.receive(&r, rview, Mode::Normal, &reply).unwrap()
    else {
        panic!("capability")
    };
    assert_ne!(boot, [0; 16]);
    assert_eq!(mode, Mode::Hitl);
    (root, p, r, primary, rr, pview, rview)
}
/// During a relay the RRLS hears the primary's HEALTH through hidden-node
/// collisions (about 31% heard in the faithful sim), so its view of the
/// primary's sequence lags several HEALTH periods. Sealed on the RRLS's
/// extrapolated view (rrls command_proxy_transport), a query and its reply
/// are accepted without widening the freshness window.
/// pyroH2: over the hidden-node relay the primary's capability reply
/// reached the RRLS after its view had moved past SEQUENCE_WINDOW, and was
/// refused as stale, so RRLS commands stayed 503. A reply that exactly
/// matches the RRLS's own outstanding query is accepted until that query's
/// timeout; nothing else is.
#[test]
fn a_delayed_reply_to_the_rrls_own_query_is_accepted_until_its_timeout() {
    let (_root, p, r) = fixtures();
    let mut primary = Runtime::new(Role::Primary);
    let mut rr = Runtime::new(Role::Rrls);
    let sealed = Transport {
        session: 7,
        sequence: 20,
    };
    primary.connect(Some(Transport {
        session: 7,
        sequence: 21,
    }));
    rr.connect(Some(sealed));
    let query = rr.query(&r, sealed).unwrap();
    let Received::Reply(reply) = primary
        .receive(
            &p,
            Transport {
                session: 7,
                sequence: 21,
            },
            Mode::Hitl,
            &query,
        )
        .unwrap()
    else {
        panic!("capability reply")
    };
    // Past the late bound the reply is refused even though it matches.
    let too_late = Transport {
        session: 7,
        sequence: 20 + LATE_REPLY_WINDOW + 1,
    };
    assert!(rr.receive(&r, too_late, Mode::Normal, &reply).is_err());
    // Beyond the 4-period window but within the query's timeout: accepted.
    let later = Transport {
        session: 7,
        sequence: 20 + SEQUENCE_WINDOW + 2,
    };
    assert!(matches!(
        rr.receive(&r, later, Mode::Normal, &reply).unwrap(),
        Received::Capability { .. }
    ));
    // Replayed once the query is answered: dropped without effect (it
    // refreshes nothing; the RRLS's repeated query draws such copies).
    assert!(matches!(
        rr.receive(&r, later, Mode::Normal, &reply).unwrap(),
        Received::Pending
    ));
}
#[test]
fn a_late_reply_that_is_not_the_rrls_own_outstanding_exchange_is_rejected() {
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    // Another query's reply (a different nonce), arriving late.
    let mut other = Runtime::new(Role::Rrls);
    other.connect(Some(rview));
    let foreign = other.query(&r, rview).unwrap();
    let Received::Reply(foreign_reply) = primary.receive(&p, pview, Mode::Hitl, &foreign).unwrap()
    else {
        panic!("capability reply")
    };
    let _ = rr.query(&r, rview).unwrap();
    let late = Transport {
        sequence: rview.sequence + SEQUENCE_WINDOW + 2,
        ..rview
    };
    assert!(
        rr.receive(&r, late, Mode::Normal, &foreign_reply).is_err(),
        "unmatched nonce"
    );
    // A command result for this RRLS's own request, delayed past the window:
    // accepted once; a replay, or a result for another request, is not.
    rr.query = None;
    let request = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [5; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    let Received::Execute(work) = primary.receive(&p, pview, Mode::Hitl, &request).unwrap() else {
        panic!("execute")
    };
    let result = primary.finish(&p, work, Outcome::Queued).unwrap();
    assert!(matches!(
        rr.receive(&r, late, Mode::Normal, &result).unwrap(),
        Received::Result { .. }
    ));
    assert!(
        rr.receive(&r, late, Mode::Normal, &result).is_err(),
        "replayed result"
    );
    let _ = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [6; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    assert!(
        rr.receive(&r, late, Mode::Normal, &result).is_err(),
        "result for another request"
    );
    // Within the normal window replies keep their existing behaviour.
    assert!(matches!(
        rr.receive(&r, rview, Mode::Normal, &result).unwrap(),
        Received::Result { .. }
    ));
}
/// Bench 2026-11-17 (relay mode): repeated underglow toggles from the RRLS
/// reached the boards, yet each ended "outcome unknown ... Primary
/// response was not confirmed". The primary queued its signed result as a
/// HOST_CONTROL frame, wrote that lane only once no SDK control was queued
/// (1.4-3 s in the fullnet), and the frame expired after 250 ms, so the
/// RRLS never heard the result inside its LATE_REPLY_WINDOW. Through both
/// meshes: the result waits out a busy lane and still confirms.
#[test]
fn a_relayed_command_result_survives_a_busy_primary_lane_and_confirms() {
    use crate::rrls::{Mesh, Role as MeshRole};
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let mut primary_mesh = Mesh::new(MeshRole::Primary, 1);
    let mut rrls_mesh = Mesh::new(MeshRole::Rrls, 2);
    rr.query = None;
    let request = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [9; 16],
            "operator".into(),
            Operation::Command("ToggleAvBayUnderglow".into()),
        )
        .unwrap();
    // RRLS -> primary.
    assert!(rrls_mesh.queue_command_proxy(&request, 0));
    let tx = rrls_mesh.begin_transmission(0).unwrap();
    let wire = tx.frame().bytes.clone();
    rrls_mesh.finish_transmission(tx, true);
    primary_mesh.incoming(true, &wire, 100);
    let bytes = primary_mesh.take_command_proxy().unwrap();
    let Received::Execute(work) = primary.receive(&p, pview, Mode::Hitl, &bytes).unwrap() else {
        panic!("execute")
    };
    let result = primary.finish(&p, work, Outcome::Queued).unwrap();
    // The primary queues its result; SDK receipts hold its lane for 1 s.
    assert!(primary_mesh.queue_command_proxy(&result, 200));
    let tx = primary_mesh
        .begin_transmission(1_200)
        .expect("the result is still owed after a 1 s busy lane");
    let wire = tx.frame().bytes.clone();
    primary_mesh.finish_transmission(tx, true);
    // Primary -> RRLS: the RRLS gets its signed result.
    rrls_mesh.incoming(true, &wire, 1_300);
    let bytes = rrls_mesh.take_command_proxy().unwrap();
    let late = Transport {
        sequence: rview.sequence + 3,
        ..rview
    };
    assert!(matches!(
        rr.receive(&r, late, Mode::Normal, &bytes).unwrap(),
        Received::Result {
            outcome: Outcome::Queued,
            ..
        }
    ));
}
/// Bench 2026-11-10: the RRLS re-sent its unanswered query each period and
/// the primary answered every copy; each later copy of the accepted answer
/// was logged as "Unsolicited primary capability".
#[test]
fn a_repeated_answer_to_an_accepted_query_is_dropped_quietly() {
    let (_root, p, r) = fixtures();
    let mut primary = Runtime::new(Role::Primary);
    let mut rr = Runtime::new(Role::Rrls);
    let rview = Transport {
        session: 7,
        sequence: 20,
    };
    let pview = Transport {
        session: 7,
        sequence: 21,
    };
    primary.connect(Some(pview));
    rr.connect(Some(rview));
    let first = rr.query(&r, rview).unwrap();
    let again = rr
        .query(
            &r,
            Transport {
                session: 7,
                sequence: 21,
            },
        )
        .unwrap();
    let Received::Reply(reply) = primary.receive(&p, pview, Mode::Hitl, &first).unwrap() else {
        panic!("capability reply")
    };
    let Received::Reply(copy) = primary
        .receive(
            &p,
            Transport {
                session: 7,
                sequence: 22,
            },
            Mode::Hitl,
            &again,
        )
        .unwrap()
    else {
        panic!("second capability reply")
    };
    assert!(matches!(
        rr.receive(&r, rview, Mode::Normal, &reply).unwrap(),
        Received::Capability { .. }
    ));
    // Arriving after the sequence window, too.
    let later = Transport {
        session: 7,
        sequence: 40,
    };
    assert!(matches!(
        rr.receive(&r, later, Mode::Normal, &copy).unwrap(),
        Received::Pending
    ));
    assert!(matches!(
        rr.receive(&r, later, Mode::Normal, &reply).unwrap(),
        Received::Pending
    ));
    // A new query is still answered normally.
    let next = rr.query(&r, later).unwrap();
    let Received::Reply(fresh) = primary
        .receive(
            &p,
            Transport {
                session: 7,
                sequence: 41,
            },
            Mode::Hitl,
            &next,
        )
        .unwrap()
    else {
        panic!("fresh capability reply")
    };
    assert!(matches!(
        rr.receive(&r, later, Mode::Normal, &fresh).unwrap(),
        Received::Capability { .. }
    ));
}
/// Native pyro_paths/rrls_relay (2026-11-23): the primary queued an RRLS
/// toggle, but the RRLS had already sealed and sent its next copy when the
/// result came back. The result (and every replay of it) carries the
/// executed first copy's digest, so matching only the latest copy ended
/// the request "outcome unknown" (about 1 in 25 RRLS commands).
#[test]
fn a_result_for_an_earlier_copy_answers_the_request() {
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let id = [9; 16];
    let operation = Operation::Command("ToggleAvBayUnderglow".into());
    let first = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            id,
            "operator".into(),
            operation.clone(),
        )
        .unwrap();
    let next_view = Transport {
        sequence: rview.sequence + 1,
        ..rview
    };
    let second = rr
        .request(
            &r,
            next_view,
            Mode::Hitl,
            id,
            "operator".into(),
            operation.clone(),
        )
        .unwrap();
    assert_ne!(
        wire::contract_digest(&first),
        wire::contract_digest(&second),
        "each copy is sealed afresh"
    );
    let Received::Execute(work) = primary.receive(&p, pview, Mode::Hitl, &first).unwrap() else {
        panic!("the first copy runs")
    };
    let reply = primary.finish(&p, work, Outcome::Queued).unwrap();
    let later = Transport {
        sequence: pview.sequence + 1,
        ..pview
    };
    let Received::Reply(replayed) = primary.receive(&p, later, Mode::Hitl, &second).unwrap() else {
        panic!("the second copy gets the cached result")
    };
    assert_eq!(replayed, reply);
    let Received::Result {
        request,
        digest,
        outcome,
        ..
    } = rr.receive(&r, next_view, Mode::Normal, &reply).unwrap()
    else {
        panic!("result")
    };
    assert_eq!(outcome, Outcome::Queued);
    let pending = Pending {
        id,
        actor: "operator".into(),
        token: String::new(),
        operation,
        plumbing_origin_utc_ms: None,
        launch_origin: None,
        session: rview.session,
        sequence: rview.sequence,
        wire: Some(second.clone()),
        copy_digests: vec![
            wire::contract_digest(&first),
            wire::contract_digest(&second),
        ],
        last_sent: Some(450),
        attempts: 2,
        created_at: 0,
    };
    assert_ne!(
        digest,
        wire::contract_digest(&second),
        "the result names the executed copy, not the latest"
    );
    assert!(result_answers(&pending, request, &digest));
    // Another request's result, or a digest this RRLS never sent, does not.
    assert!(!result_answers(&pending, [8; 16], &digest));
    assert!(!result_answers(&pending, request, &[0; 16]));
}
#[test]
fn capability_exchange_survives_a_lagging_health_view() {
    let (_root, p, r) = fixtures();
    let mut primary = Runtime::new(Role::Primary);
    let mut rr = Runtime::new(Role::Rrls);
    // Last HEALTH heard was 20, 4 s ago: the RRLS estimates 26 (650 ms
    // periods) while the primary has actually reached 28.
    let rview = Transport {
        session: 7,
        sequence: 26,
    };
    let pview = Transport {
        session: 7,
        sequence: 28,
    };
    primary.connect(Some(pview));
    rr.connect(Some(rview));
    let query = rr.query(&r, rview).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pview, Mode::Hitl, &query).unwrap() else {
        panic!("capability reply")
    };
    assert!(matches!(
        rr.receive(&r, rview, Mode::Normal, &reply).unwrap(),
        Received::Capability { .. }
    ));
    // Freshness is unchanged: the unextrapolated view (8 periods behind)
    // is still refused by the primary.
    let stale = rr
        .query(
            &r,
            Transport {
                session: 7,
                sequence: 20,
            },
        )
        .unwrap();
    assert!(primary.receive(&p, pview, Mode::Hitl, &stale).is_err());
}
#[test]
fn signed_control_roundtrip_uses_primary_build_and_replays_exact_result_without_execution() {
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let request = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [2; 16],
            "operator".into(),
            Operation::Command("DeployParachute".into()),
        )
        .unwrap();
    if !crate::runtime_mode::is_hitl() {
        assert!(
            serde_json::from_str::<crate::types::TelemetryCommand>("\"DeployParachute\"").is_err(),
            "normal RRLS must not need a local HITL command variant"
        );
    }
    let Received::Execute(work) = primary.receive(&p, pview, Mode::Hitl, &request).unwrap() else {
        panic!("one execution")
    };
    assert!(matches!(work.operation,Operation::Command(ref name) if name=="DeployParachute"));
    assert!(matches!(
        primary.receive(&p, pview, Mode::Hitl, &request).unwrap(),
        Received::Pending
    ));
    let reply = primary.finish(&p, work, Outcome::Queued).unwrap();
    let Received::Result {
        request: id,
        digest,
        outcome,
        ..
    } = rr.receive(&r, rview, Mode::Normal, &reply).unwrap()
    else {
        panic!("result")
    };
    assert_eq!(id, [2; 16]);
    assert_eq!(digest, wire::contract_digest(&request));
    assert_eq!(outcome, Outcome::Queued);
    let Received::Reply(replayed) = primary.receive(&p, pview, Mode::Hitl, &request).unwrap()
    else {
        panic!("replay no execution")
    };
    assert_eq!(replayed, reply);
}
#[test]
fn stale_session_mode_reconnect_and_changed_id_contract_are_rejected() {
    let (_root, p, r, mut primary, rr, pview, rview) = connected();
    let request = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [3; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    assert!(primary.receive(&p, pview, Mode::Normal, &request).is_err());
    let _ = primary.receive(&p, pview, Mode::Hitl, &request).unwrap();
    let changed = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [3; 16],
            "operator".into(),
            Operation::Command("Abort".into()),
        )
        .unwrap();
    assert!(primary.receive(&p, pview, Mode::Hitl, &changed).is_err());
    assert!(
        primary
            .receive(
                &p,
                Transport {
                    sequence: 25,
                    ..pview
                },
                Mode::Hitl,
                &request
            )
            .is_err()
    );
    primary.connect(None);
    primary.connect(Some(pview));
    assert!(
        primary.receive(&p, pview, Mode::Hitl, &request).is_err(),
        "same32-bit session after reconnect cannot reuse old boot proof"
    );
}
#[test]
fn result_cache_is_bounded_and_observations_are_exact_signed_snapshots() {
    assert_eq!(elapsed_upper_bound(100, 101), u64::MAX);
    assert_eq!(elapsed_upper_bound(100, 90), 10);
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    primary.observation = vec![7; 96];
    rr.capability = None;
    let query = rr.query(&r, rview).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pview, Mode::Hitl, &query).unwrap() else {
        panic!("capability")
    };
    assert_eq!(reply.len(), 238);
    let Received::Capability { observation, .. } =
        rr.receive(&r, rview, Mode::Normal, &reply).unwrap()
    else {
        panic!("capability")
    };
    assert_eq!(observation, vec![7; 96]);
    let mut first = None;
    for id in 1..=MAX_RESULTS + 1 {
        let request = rr
            .request(
                &r,
                rview,
                Mode::Hitl,
                [id as u8; 16],
                "operator".into(),
                Operation::Command("Pilot".into()),
            )
            .unwrap();
        let received = primary.receive(&p, pview, Mode::Hitl, &request);
        if id > MAX_RESULTS {
            assert!(received.is_err());
            break;
        }
        let Received::Execute(work) = received.unwrap() else {
            panic!("execute")
        };
        let reply = primary.finish(&p, work, Outcome::Queued).unwrap();
        assert_eq!(reply.len(), 246);
        if id == 1 {
            first = Some((request, reply));
        }
    }
    assert_eq!(primary.results.len(), MAX_RESULTS);
    primary.observation = vec![9; 96];
    let (request, original) = first.unwrap();
    let Received::Reply(replay) = primary.receive(&p, pview, Mode::Hitl, &request).unwrap() else {
        panic!("cached")
    };
    assert_eq!(
        replay, original,
        "replay must never refresh cached observation age"
    );
    primary.observation = vec![0; 97];
    let query = rr.query(&r, rview).unwrap();
    assert!(primary.receive(&p, pview, Mode::Hitl, &query).is_err());
}
#[test]
fn capability_recovery_uses_a_fresh_nonce_per_discovery_round() {
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let old = rr.query(&r, rview).unwrap();
    rr.query = None; // The worker changes only this nonce after cooldown.
    let new = rr.query(&r, rview).unwrap();
    assert_ne!(old, new);
    let Received::Reply(old_reply) = primary.receive(&p, pview, Mode::Hitl, &old).unwrap() else {
        panic!("old query")
    };
    assert!(rr.receive(&r, rview, Mode::Normal, &old_reply).is_err());
    let Received::Reply(new_reply) = primary.receive(&p, pview, Mode::Hitl, &new).unwrap() else {
        panic!("new query")
    };
    assert!(matches!(
        rr.receive(&r, rview, Mode::Normal, &new_reply).unwrap(),
        Received::Capability { .. }
    ));
}
/// Bench 2026-11-11 15:30: one lost request or reply wiped the RRLS's
/// capability ("Primary response was not confirmed"), and every later
/// request was refused until discovery succeeded again on a full channel.
/// The capability survives an unanswered request and a brief transport
/// loss in the same primary session; the primary's checks are unchanged.
#[test]
fn a_valid_capability_survives_lost_air_and_only_the_primary_retires_it() {
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let held = rr.capability.expect("capability");
    // Request sealed and lost on the air: nothing came back.
    let _lost = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [8; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    // HEALTH unheard past PROXY_LEASE_MS, then heard again: same session.
    rr.connect(None);
    assert!(rr.capability.is_none(), "no capability while disconnected");
    rr.connect(Some(rview));
    assert_eq!(rr.capability, Some(held), "same primary session keeps it");
    let next = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [9; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    assert!(matches!(
        primary.receive(&p, pview, Mode::Hitl, &next).unwrap(),
        Received::Execute(_)
    ));
    // Freshness is still enforced on the restored capability.
    let stale = rr
        .request(
            &r,
            Transport {
                sequence: 10,
                ..rview
            },
            Mode::Hitl,
            [10; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    assert!(primary.receive(&p, pview, Mode::Hitl, &stale).is_err());
    // A new primary session (the primary restarted) never inherits it.
    rr.connect(None);
    rr.connect(Some(Transport {
        session: 8,
        ..rview
    }));
    assert!(rr.capability.is_none());
    rr.connect(Some(rview));
    assert!(
        rr.capability.is_none(),
        "dropped once another session was seen"
    );
    // Past its time-to-live a kept capability is not restored, even for
    // the same session.
    let (_root, _p, _r, _primary, mut rr, _pview, rview) = connected();
    rr.connect(None);
    let (session, capability, lost) = rr.cached_capability.unwrap();
    rr.cached_capability = Some((session, capability, lost - CACHED_CAPABILITY_TTL));
    rr.connect(Some(rview));
    assert!(rr.capability.is_none(), "expired");
    // The primary retires an old boot itself: a request sealed on it is
    // refused, and the next Capability replaces it.
    let (_root, p, r, mut primary, mut rr, pview, rview) = connected();
    let old = rr.capability.unwrap().0;
    primary.connect(None);
    primary.connect(Some(pview));
    let refused = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [11; 16],
            "operator".into(),
            Operation::Command("Pilot".into()),
        )
        .unwrap();
    assert!(primary.receive(&p, pview, Mode::Hitl, &refused).is_err());
    rr.query = None;
    let query = rr.query_observe(&r, rview).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pview, Mode::Hitl, &query).unwrap() else {
        panic!("capability reply")
    };
    assert!(matches!(
        rr.receive(&r, rview, Mode::Normal, &reply).unwrap(),
        Received::Capability { .. }
    ));
    assert_ne!(rr.capability.unwrap().0, old);
}
/// The RRLS sends up to REQUEST_COPIES copies of one sealed request. The
/// primary executes it once per request nonce (its results cache, keyed by
/// request id and contract digest) and answers every later copy with the
/// cached signed result or Pending, never a second execution. This covers
/// pyro, Abort and every other proxied command alike.
#[test]
fn every_copy_of_a_request_executes_at_most_once() {
    for command in [
        "DeployParachute",
        "ExpandParachute",
        "Pilot",
        "ToggleAvBayUnderglow",
    ] {
        let (_root, p, r, mut primary, rr, pview, rview) = connected();
        let id = nonce();
        let request = rr
            .request(
                &r,
                rview,
                Mode::Hitl,
                id,
                "operator".into(),
                Operation::Command(command.into()),
            )
            .unwrap();
        let mut executions = 0;
        let mut work = None;
        // Copies spread over the whole freshness window, some before and
        // some after the primary finished the first.
        for copy in 0..REQUEST_COPIES {
            let view = Transport {
                sequence: pview.sequence + u32::from(copy) / 2,
                ..pview
            };
            match primary.receive(&p, view, Mode::Hitl, &request).unwrap() {
                Received::Execute(w) => {
                    executions += 1;
                    work = Some(w);
                }
                Received::Pending | Received::Reply(_) => {}
                _ => panic!("unexpected"),
            }
            if copy == 1 {
                primary
                    .finish(&p, work.take().unwrap(), Outcome::Queued)
                    .unwrap();
            }
        }
        assert_eq!(executions, 1, "{command}");
        // A copy past the freshness window is refused, not executed.
        let late = Transport {
            sequence: pview.sequence + SEQUENCE_WINDOW,
            ..pview
        };
        assert!(!matches!(
            primary.receive(&p, late, Mode::Hitl, &request),
            Ok(Received::Execute(_))
        ));
    }
}
#[test]
fn a_late_result_upgrades_only_the_matching_unconfirmed_request() {
    let id = [0x5a; 16];
    let unknown = Some(RequestStatus {
        request_id: hex(&id),
        operation: "Pilot".into(),
        phase: "unknown",
        primary_accepted: false,
        device_confirmed: false,
        error: Some(
            "Primary response was not confirmed; inspect actual state before retrying.".into(),
        ),
    });
    let mut last = unknown.clone();
    upgrade_late_result(&mut last, [0x5b; 16], &Outcome::Queued);
    assert_eq!(last.as_ref().unwrap().phase, "unknown");
    upgrade_late_result(&mut last, id, &Outcome::Queued);
    let accepted = last.clone().unwrap();
    assert_eq!(
        (accepted.phase, accepted.primary_accepted, accepted.error),
        ("accepted_by_primary", true, None)
    );
    // Only an "unknown" status is rewritten.
    upgrade_late_result(&mut last, id, &Outcome::Busy);
    assert_eq!(last.as_ref().unwrap().phase, "accepted_by_primary");
    let mut last = unknown;
    upgrade_late_result(&mut last, id, &Outcome::Busy);
    assert_eq!(last.as_ref().unwrap().phase, "rejected_by_primary");
    assert!(!last.unwrap().primary_accepted);
}
#[test]
fn frame_bound_and_signed_identity_role_tamper_checks() {
    let (_root, p, r, mut primary, rr, pview, rview) = connected();
    let largest = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [4; 16],
            "u".repeat(64),
            Operation::Command("C".repeat(48)),
        )
        .unwrap();
    assert!(largest.len() <= 256);
    assert!(primary.receive(&p, pview, Mode::Hitl, &largest).is_ok());
    for index in [3, 4, 12, 20, 28, 36, 52, largest.len() - 1] {
        let mut corrupt = largest.clone();
        corrupt[index] ^= 1;
        assert!(wire::open(&p, &corrupt, "rrls").is_err());
    }
    assert!(wire::open(&r, &largest, "primary").is_err());
    assert!(wire::open(&p, &largest, "primary").is_err());
    assert!(
        rr.request(
            &r,
            rview,
            Mode::Hitl,
            [5; 16],
            "u".repeat(65),
            Operation::Command("Pilot".into())
        )
        .is_err()
    );
    assert!(
        rr.request(
            &r,
            rview,
            Mode::Hitl,
            [5; 16],
            "u".into(),
            Operation::Command("AutomaticAbort".into())
        )
        .is_err()
    );
}
/// The radio writer recognises an RRLS operator's manual Abort in its sealed
/// request (link v2: it is never dropped for size), and the bound of the
/// largest one (MAX_ACTOR) is its real length.
#[test]
fn a_sealed_abort_request_is_recognised_and_bounded() {
    let (_root, _p, r, _primary, rr, _pview, rview) = connected();
    let actor = "u".repeat(wire::MAX_ACTOR);
    let abort = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [6; 16],
            actor.clone(),
            Operation::Command("Abort".into()),
        )
        .unwrap();
    assert!(is_abort_request_unchecked(&abort));
    assert_eq!(abort.len(), MAX_ABORT_REQUEST_WIRE);
    for command in ["Pilot", "StartFill"] {
        let other = rr
            .request(
                &r,
                rview,
                Mode::Hitl,
                [7; 16],
                actor.clone(),
                Operation::Command(command.into()),
            )
            .unwrap();
        assert!(!is_abort_request_unchecked(&other), "{command}");
    }
    let short = rr
        .request(
            &r,
            rview,
            Mode::Hitl,
            [8; 16],
            "op".into(),
            Operation::Command("Abort".into()),
        )
        .unwrap();
    assert!(is_abort_request_unchecked(&short));
}
