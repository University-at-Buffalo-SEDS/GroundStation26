use super::*;
#[tokio::test]
async fn board_abort_signed_observe_never_demands_and_refresh_is_deduped_rate_limited_and_session_bound()
 {
    let (_root, p, r, mut primary, mut rr, pv, rv) = super::tests::connected();
    let state = crate::state::tests::test_app_state().await;
    primary.observation = crate::primary_mirror::encode_control_observation(&state, 96);
    assert_eq!(primary.observation.len(), 89);
    let legacy = rr.query(&r, rv).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pv, Mode::Normal, &legacy).unwrap() else {
        panic!("legacy reply")
    };
    let Received::Capability { observation, .. } =
        rr.receive(&r, rv, Mode::Normal, &reply).unwrap()
    else {
        panic!("legacy cap")
    };
    assert_eq!(observation.len(), 57);
    assert!(!primary.extended_observation);
    assert!(!primary.take_readiness_demand());
    let observe = rr.query_observe(&r, rv).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pv, Mode::Normal, &observe).unwrap() else {
        panic!("observe reply")
    };
    let Received::Capability { observation, .. } =
        rr.receive(&r, rv, Mode::Normal, &reply).unwrap()
    else {
        panic!("observe cap")
    };
    assert_eq!(observation.len(), 89);
    assert!(primary.extended_observation);
    assert!(!primary.take_readiness_demand());
    let refresh = rr.query_for_readiness(&r, rv, true).unwrap();
    let mut unsigned = refresh.clone();
    *unsigned.last_mut().unwrap() ^= 1;
    assert!(primary.receive(&p, pv, Mode::Normal, &unsigned).is_err());
    assert!(!primary.take_readiness_demand());
    assert!(
        primary
            .receive(
                &p,
                Transport {
                    session: pv.session + 1,
                    ..pv
                },
                Mode::Normal,
                &refresh
            )
            .is_err()
    );
    assert!(!primary.take_readiness_demand());
    let Received::Reply(reply) = primary.receive(&p, pv, Mode::Normal, &refresh).unwrap() else {
        panic!("refresh reply")
    };
    assert!(primary.take_readiness_demand());
    assert!(!primary.take_readiness_demand());
    assert!(primary.receive(&p, pv, Mode::Normal, &refresh).is_ok());
    assert!(
        !primary.take_readiness_demand(),
        "exact signed replay cannot schedule another batch"
    );
    rr.receive(&r, rv, Mode::Normal, &reply).unwrap();
    let another = rr.query_for_readiness(&r, rv, true).unwrap();
    primary.receive(&p, pv, Mode::Normal, &another).unwrap();
    assert!(
        !primary.take_readiness_demand(),
        "new nonce does not bypass five-second request budget"
    );
    let mode = rr.capability.unwrap().1;
    let view = rr.session;
    // An unsupported extension does not mutate the transport lease/capability.
    assert!(rr.receive(&r, rv, Mode::Normal, &unsigned).is_err());
    assert_eq!(rr.session, view);
    assert_eq!(rr.capability.unwrap().1, mode);
    primary.connect(Some(Transport {
        session: pv.session + 1,
        ..pv
    }));
    assert!(!primary.extended_observation);
    assert!(!primary.take_readiness_demand());
}
#[test]
fn board_abort_legacy_peer_loses_only_origin_bound_launch_capabilities() {
    let full = supported_commands_mask();
    let legacy = supported_commands_mask_for_peer(false);
    assert_eq!(supported_commands_mask_for_peer(true), full);
    for (index, name) in command_catalog().iter().enumerate() {
        let bit = 1u64 << index;
        if matches!(
            *name,
            "Launch" | "GroundStationLaunch" | "AdvanceFlightState" | "RewindFlightState"
        ) {
            assert_eq!(legacy & bit, 0, "{name}");
        } else {
            assert_eq!(legacy & bit, full & bit, "{name}");
        }
    }
}
#[tokio::test]
async fn board_abort_legacy_query_restores_same_session_legacy_reply_after_peer_restart() {
    let (_root, p, r, mut primary, mut rr, pv, rv) = super::tests::connected();
    let state = crate::state::tests::test_app_state().await;
    primary.observation = crate::primary_mirror::encode_control_observation(&state, 96);
    let observe = rr.query_observe(&r, rv).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pv, Mode::Normal, &observe).unwrap() else {
        panic!("reply")
    };
    rr.receive(&r, rv, Mode::Normal, &reply).unwrap();
    assert!(primary.extended_observation);
    let old = rr.query(&r, rv).unwrap();
    let Received::Reply(reply) = primary.receive(&p, pv, Mode::Normal, &old).unwrap() else {
        panic!("reply")
    };
    let Received::Capability { observation, .. } =
        rr.receive(&r, rv, Mode::Normal, &reply).unwrap()
    else {
        panic!("cap")
    };
    assert_eq!(observation.len(), 57);
    assert!(!primary.extended_observation);
    assert!(!primary.take_readiness_demand());
    assert!(!crate::primary_mirror::observation_has_board_guard(
        &observation
    ));
    assert!(crate::primary_mirror::accept_control_observation(
        &state,
        &observation,
        0
    ));
    assert!(!crate::primary_mirror::launch_provenance_current(&state));
}
