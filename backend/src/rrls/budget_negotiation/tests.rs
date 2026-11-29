use super::*;
fn n(value: u8) -> Nonce {
    Nonce::new([value; 16]).unwrap()
}
fn reply(nonce: Nonce, profile: Profile) -> [u8; 39] {
    let mut b = [0; 39];
    b[..3].copy_from_slice(&[RF_MARKER, 1, 1]);
    b[3..19].copy_from_slice(&nonce.0);
    b[19..23].copy_from_slice(&profile.baud.to_le_bytes());
    b[23..27].copy_from_slice(&profile.usable_bps.to_le_bytes());
    b[27] = profile.rf_share;
    b[28..30].copy_from_slice(&profile.overhead.to_le_bytes());
    b[30..32].copy_from_slice(&profile.burst_ms.to_le_bytes());
    b[32..34].copy_from_slice(&profile.gap_ms.to_le_bytes());
    b[34] = profile.flags;
    let c = crc(&b[..35]);
    b[35..].copy_from_slice(&c.to_le_bytes());
    b
}
fn pair() -> (Primary, Relay) {
    let mut p = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    let mut r = Relay::new(n(1), Shares::CANDIDATE, Profile::MATCHED).unwrap();
    assert!(p.health_issued(
        Health {
            seq: 1,
            direct: false
        },
        0
    ));
    assert!(r.health(
        7,
        Health {
            seq: 1,
            direct: false
        },
        0,
        n(2)
    ));
    assert!(
        r.profile_observed(reply(r.nonce, Profile::MATCHED))
            .unwrap()
            .matches(Profile::MATCHED)
    );
    (p, r)
}
fn high() -> (Primary, Relay, Message) {
    let (mut p, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    r.committed(offer, 1, n(9), true);
    let grant = p.incoming(offer, 2).unwrap();
    p.committed(grant, 2, true);
    let ack = r.incoming(grant, 3, n(9)).unwrap();
    r.committed(ack, 3, n(9), true);
    p.incoming(ack, 4);
    assert_eq!(p.share, 15);
    assert_eq!(r.share(4, n(9)), 50);
    (p, r, grant)
}
#[test]
fn primary_without_rrls_reaches_direct_share_and_falls_back_when_one_appears() {
    let shares = Shares::CANDIDATE;
    // The direct share still conserves air with RF and a base-share relay.
    assert!(shares.valid(Profile::MATCHED));
    assert!(
        u16::from(shares.primary_direct)
            + u16::from(Profile::MATCHED.rf_share)
            + u16::from(shares.relay_base)
            <= 100
    );
    let mut p = Primary::new(7, shares, Profile::MATCHED).unwrap();
    assert_eq!(p.share(0), 15);
    p.health_issued(
        Health {
            seq: 1,
            direct: true,
        },
        100,
    );
    // Relay absent: the revoke handshake never completes.
    assert!(p.start_revoke(n(4), 100).is_some());
    let mut seq = 2;
    for at in (1_100..100 + NO_RELAY_DIRECT_MS).step_by(500) {
        p.health_issued(Health { seq, direct: true }, at);
        seq += 1;
        assert_eq!(p.share(at), 15, "no handshake and not yet long enough");
    }
    assert_eq!(p.share(100 + NO_RELAY_DIRECT_MS - 1), 15);
    assert_eq!(p.share(100 + NO_RELAY_DIRECT_MS), 25);
    // A lost direct link restarts the wait.
    assert!(p.health_issued(Health { seq, direct: false }, 50_000));
    assert_eq!(p.share(50_001), 15);
    assert!(p.health_issued(
        Health {
            seq: seq + 1,
            direct: true
        },
        51_000
    ));
    assert_eq!(p.share(51_000 + NO_RELAY_DIRECT_MS - 1), 15);
    assert_eq!(p.share(51_000 + NO_RELAY_DIRECT_MS), 25);
    // An RRLS appears: back to 15 until the normal handshake confirms.
    let (_, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    let at = 51_000 + NO_RELAY_DIRECT_MS + 1;
    p.incoming(offer, at);
    assert_eq!(p.share(at), 15);
    assert_eq!(p.share(at + NO_RELAY_DIRECT_MS - 1), 15);
    assert_eq!(p.share(at + NO_RELAY_DIRECT_MS), 25);
}

#[test]
fn defaults_and_conservation_reject_bad_profiles() {
    assert!(Shares::CANDIDATE.valid(Profile::MATCHED));
    assert!(
        Shares::CANDIDATE.valid(Profile::shipped()),
        "the shipped drain profile (RF share 100) still negotiates a budget"
    );
    let mut bad = Profile::MATCHED;
    bad.rf_share = 40;
    assert!(!Shares::CANDIDATE.valid(bad));
    let bad = Shares {
        relay_high: 51,
        ..Shares::CANDIDATE
    };
    assert!(Primary::new(7, bad, Profile::MATCHED).is_none());
    let p = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    let mut r = Relay::new(n(1), Shares::CANDIDATE, Profile::MATCHED).unwrap();
    assert_eq!(p.share, 15);
    assert_eq!(r.share(0, n(9)), 35);
}
#[test]
fn rf_exact_wire_sizes_crc_nonce_and_mismatches() {
    let query = rf_query(n(2));
    assert_eq!(query.len(), 23);
    assert_eq!(
        query,
        [
            0xEE, 1, 0, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 241, 234, 253, 247
        ]
    );
    assert_eq!(
        super::super::decode(&query).map(|(kind, _)| kind),
        Some(RF_KIND)
    );
    assert_eq!(crc(&query[..19]), u32le(&query[19..]).unwrap());
    let good = reply(n(2), Profile::MATCHED);
    assert_eq!(
        good,
        [
            0xEE, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 0, 194, 1, 0, 0, 125, 0, 0,
            35, 16, 0, 100, 0, 55, 0, 0, 149, 176, 245, 252
        ]
    );
    assert_eq!(rf_profile(&good, n(2)), Some(Profile::MATCHED));
    assert!(rf_profile(&good, n(3)).is_none());
    let mut bad = good;
    bad[38] ^= 1;
    assert!(rf_profile(&bad, n(2)).is_none());
    for flags in [1, 2, 4] {
        let observed = Profile {
            flags,
            ..Profile::MATCHED
        };
        assert!(
            !rf_profile(&reply(n(2), observed), n(2))
                .unwrap()
                .matches(Profile::MATCHED)
        );
    }
    // Bit 3 declares the air turn cadence: tuples match with or without it,
    // a mismatch names the cause, and bits 0-2 (flow control, LoRa
    // scheduler, UART format) still disqualify it.
    let turns = Profile {
        flags: Profile::TURN_CADENCE,
        ..Profile::MATCHED
    };
    assert!(turns.valid() && turns.matches(turns));
    assert_eq!(rf_profile(&reply(n(2), turns), n(2)), Some(turns));
    assert!(Profile::MATCHED.matches(Profile::MATCHED));
    assert!(!Profile::MATCHED.matches(turns));
    let old_peer = Profile::MATCHED.mismatch_reason(turns).unwrap();
    assert!(
        old_peer.contains("does not declare the air turn cadence") && old_peer.contains("predates"),
        "{old_peer}"
    );
    let newer_peer = turns.mismatch_reason(Profile::MATCHED).unwrap();
    assert!(newer_peer.contains("this station does not"), "{newer_peer}");
    assert!(
        Profile {
            flags: 2,
            ..Profile::MATCHED
        }
        .mismatch_reason(turns)
        .unwrap()
        .contains("unknown flags")
    );
    assert!(turns.mismatch_reason(turns).is_none());
    for bad in [1u8, 2, 4] {
        let with_bad = Profile {
            flags: Profile::TURN_CADENCE | bad,
            ..Profile::MATCHED
        };
        assert!(!with_bad.matches(turns) && !with_bad.valid());
    }
    let observed = Profile {
        rf_share: 40,
        ..Profile::MATCHED
    };
    assert_eq!(rf_profile(&reply(n(2), observed), n(2)), Some(observed));
    assert!(!observed.matches(Profile::MATCHED));
    assert!(Nonce::new([0; 16]).is_none());
}
#[test]
fn wire_messages_exact_roundtrip_reject_trailing_tags_and_zero() {
    let c = Context {
        session: 7,
        seq: 1,
        nonce: n(2),
    };
    for message in [
        Message::Offer {
            context: c,
            rf_reply: reply(n(2), Profile::MATCHED),
        },
        Message::Grant(c),
        Message::HighAck(c),
        Message::Revoke(c),
        Message::BaseAck {
            revoke: c,
            relay_nonce: n(3),
        },
    ] {
        let frame = encode(message);
        assert_eq!(decode(frame.wire()), Some(message));
        let mut bad = frame;
        bad.bytes[2] = 99;
        let v = crc(&bad.bytes[..bad.len - 4]);
        bad.bytes[bad.len - 4..bad.len].copy_from_slice(&v.to_le_bytes());
        assert!(decode(bad.wire()).is_none());
        let mut extra = frame.wire().to_vec();
        extra.push(0);
        assert!(decode(&extra).is_none());
        let mut zero = frame;
        zero.bytes[11..27].fill(0);
        let v = crc(&zero.bytes[..zero.len - 4]);
        zero.bytes[zero.len - 4..zero.len].copy_from_slice(&v.to_le_bytes());
        assert!(decode(zero.wire()).is_none());
    }
}
#[test]
fn partial_offer_cannot_authorize_and_duplicate_grant_is_bounded() {
    let (mut p, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    r.committed(offer, 1, n(9), false);
    let grant = p.incoming(offer, 2).unwrap();
    assert!(r.incoming(grant, 3, n(9)).is_none());
    assert_eq!(r.share(3, n(9)), 35);
    r.committed(offer, 4, n(9), true);
    let ack = r.incoming(grant, 5, n(9)).unwrap();
    r.committed(ack, 5, n(9), true);
    assert!(r.incoming(grant, 6, n(9)).is_none());
    assert!(r.health(
        7,
        Health {
            seq: 2,
            direct: false
        },
        500,
        n(9)
    ));
    let ack = r.incoming(grant, 1005, n(9)).unwrap();
    r.committed(ack, 1005, n(9), true);
    assert_eq!(r.share(1005, n(9)), 50);
}
#[test]
fn restore_requires_fresh_revoke_ack_and_existing_true_health() {
    let (mut p, mut r, old_grant) = high();
    assert!(p.health_issued(
        Health {
            seq: 2,
            direct: true
        },
        500
    ));
    let revoke = p.start_revoke(n(50), 501).unwrap();
    assert_eq!(p.share, 15);
    assert!(
        r.incoming(revoke, 502, n(3)).is_none(),
        "REVOKE cannot stand in for HEALTH"
    );
    assert_eq!(r.share(502, n(3)), 50);
    assert!(r.health(
        7,
        Health {
            seq: 2,
            direct: true
        },
        503,
        n(3)
    ));
    assert_eq!(r.share(503, n(9)), 35);
    let ack = r.incoming(revoke, 504, n(4)).unwrap();
    assert_eq!(r.share(504, n(9)), 35);
    p.incoming(ack, 505);
    assert_eq!(p.share, 25);
    assert!(r.incoming(old_grant, 506, n(9)).is_none());
    assert_eq!(
        r.incoming(revoke, 506, n(9)),
        Some(ack),
        "same revoke is idempotent before full reply commit"
    );
    r.committed(ack, 506, n(9), true);
    assert!(r.incoming(revoke, 507, n(9)).is_none());
}
#[test]
fn primary_u32_aba_old_base_ack_cannot_match_fresh_challenge() {
    let (mut p, mut r, _) = high();
    p.health_issued(
        Health {
            seq: 2,
            direct: true,
        },
        500,
    );
    r.health(
        7,
        Health {
            seq: 2,
            direct: true,
        },
        500,
        n(3),
    );
    let revoke = p.start_revoke(n(50), 501).unwrap();
    let old_ack = r.incoming(revoke, 502, n(4)).unwrap();
    let mut reboot = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    reboot.health_issued(
        Health {
            seq: 2,
            direct: true,
        },
        500,
    );
    reboot.start_revoke(n(51), 501);
    reboot.incoming(old_ack, 503);
    assert_eq!(reboot.share, 15);
}
#[test]
fn relay_restart_and_session_aba_invalidate_old_grants() {
    let (_, mut r, grant) = high();
    let mut reboot = Relay::new(n(80), Shares::CANDIDATE, Profile::MATCHED).unwrap();
    reboot.health(
        7,
        Health {
            seq: 1,
            direct: false,
        },
        0,
        n(81),
    );
    assert!(reboot.incoming(grant, 1, n(9)).is_none());
    assert_eq!(reboot.share(1, n(9)), 35);
    assert!(r.health(
        8,
        Health {
            seq: 0,
            direct: false
        },
        500,
        n(3)
    ));
    assert!(r.health(
        7,
        Health {
            seq: 2,
            direct: false
        },
        501,
        n(4)
    ));
    assert!(r.incoming(grant, 502, n(9)).is_none());
    assert_eq!(r.share(502, n(9)), 35);
}
#[test]
fn lease_expiry_backstep_and_reused_entropy_fail_closed() {
    let (_, mut r, grant) = high();
    assert_eq!(r.share(2000, n(3)), 35);
    assert!(r.incoming(grant, 2001, n(9)).is_none());
    assert!(r.health(
        7,
        Health {
            seq: 2,
            direct: false
        },
        2002,
        n(4)
    ));
    assert_eq!(r.share(10, n(5)), 35);
    assert!(r.incoming(grant, 11, n(9)).is_none());
    let (_, mut r, _) = high();
    let same = r.nonce;
    assert_eq!(r.share(2000, same), 35);
    assert!(r.profile_observed(reply(same, Profile::MATCHED)).is_none());
    assert!(r.offer(2001, n(9)).is_none());
}
#[test]
fn same_context_retry_offer_accepts_earlier_still_recent_health_proof() {
    let (mut p, mut r) = pair();
    let first = r.offer(1, n(9)).unwrap();
    r.committed(first, 1, n(9), true);
    p.health_issued(
        Health {
            seq: 2,
            direct: false,
        },
        500,
    );
    r.health(
        7,
        Health {
            seq: 2,
            direct: false,
        },
        500,
        n(9),
    );
    let second = r.offer(1001, n(9)).unwrap();
    r.committed(second, 1001, n(9), true);
    let old_grant = p.incoming(first, 1002).unwrap();
    assert!(r.incoming(old_grant, 1003, n(9)).is_some());
    assert_eq!(r.share(1003, n(9)), 50);
}
#[test]
fn history_wrap_false_boundary_and_duplicate_health_do_not_renew_lease() {
    let mut h = History::default();
    assert!(h.add(Health {
        seq: u32::MAX - 1,
        direct: false
    }));
    assert!(h.add(Health {
        seq: u32::MAX,
        direct: true
    }));
    assert!(h.add(Health {
        seq: 0,
        direct: true
    }));
    assert!(h.after_false(0));
    assert!(!h.add(Health {
        seq: 0,
        direct: true
    }));
    assert!(h.add(Health {
        seq: 1,
        direct: false
    }));
    assert!(!h.after_false(0));
    let (_, mut r, _) = high();
    assert!(!r.health(
        7,
        Health {
            seq: 1,
            direct: false
        },
        1999,
        n(3)
    ));
    assert_eq!(r.share(2000, n(4)), 35);
}
#[test]
fn bounded_retries_no_busy_spend_no_idle_credit_and_legacy_conservative() {
    let (mut p, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    r.committed(offer, 1, n(9), false);
    assert!(r.offer(1, n(9)).is_some());
    let grant = p.incoming(offer, 2).unwrap();
    p.committed(grant, 2, false);
    assert!(p.retry_message(2).is_some());
    for step in 0..3u64 {
        let now = 10 + step * 500;
        let seq = 2 + step as u32;
        p.health_issued(Health { seq, direct: false }, now);
        r.health(7, Health { seq, direct: false }, now, n(9));
    }
    // A legacy peer never sends GRANT: observed RF40 also cannot certify one.
    let old = Profile {
        rf_share: 40,
        ..Profile::MATCHED
    };
    r.profile_observed(reply(r.nonce, old));
    assert!(r.offer(1600, n(9)).is_none());
    assert_eq!(r.share(1600, n(9)), 35);
    let mut retry = Retry::default();
    for now in [0, 1000, 3000, 7000, 15000] {
        assert!(retry.ready(now));
        retry.committed(now);
    }
    assert!(retry.ready(99_000));
}
#[test]
fn delayed_grant_is_revoked_even_before_it_was_applied() {
    let (mut p, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    r.committed(offer, 1, n(9), true);
    let old = p.incoming(offer, 2).unwrap();
    let nonce = r.nonce;
    assert!(r.health(
        7,
        Health {
            seq: 2,
            direct: true
        },
        500,
        n(3)
    ));
    assert_ne!(r.nonce, nonce);
    assert!(r.health(
        7,
        Health {
            seq: 3,
            direct: false
        },
        501,
        n(4)
    ));
    assert!(r.incoming(old, 502, n(9)).is_none());
    assert_eq!(r.share(502, n(9)), 35);
}
#[test]
fn completed_grant_dedup_survives_next_fallback_health() {
    let (mut p, mut r) = pair();
    let offer = r.offer(1, n(9)).unwrap();
    r.committed(offer, 1, n(9), true);
    let grant = p.incoming(offer, 2).unwrap();
    let ack = r.incoming(grant, 3, n(9)).unwrap();
    p.incoming(ack, 4);
    assert!(p.health_issued(
        Health {
            seq: 2,
            direct: false
        },
        500
    ));
    assert!(
        p.incoming(offer, 501).is_none(),
        "500ms HEALTH must not manufacture a new negotiation retry budget"
    );
}

#[test]
fn retry_progresses_after_four_lost_offers_and_stops_after_proof() {
    let (mut p, mut r) = pair();
    let mut last = 0;
    for (attempt, now) in [1, 1001, 3001, 7001, 15001].into_iter().enumerate() {
        while last + 500 <= now {
            last += 500;
            let h = Health {
                seq: 1 + (last / 500) as u32,
                direct: false,
            };
            assert!(p.health_issued(h, last));
            assert!(r.health(7, h, last, n(9)));
        }
        let offer = r
            .offer(now, n(9))
            .expect("one retained retry owner recovers after3 losses");
        r.committed(offer, now, n(9), true);
        if attempt == 4 {
            let grant = p.incoming(offer, now + 1).unwrap();
            let ack = r.incoming(grant, now + 2, n(9)).unwrap();
            p.incoming(ack, now + 3);
            assert_eq!(r.share(now + 3, n(9)), 50);
            assert!(r.offer(now + 4, n(9)).is_none());
        }
    }
}
#[test]
fn owned_responses_survive_three_and_five_second_radio_delay() {
    for delay in [3000, 5000] {
        let (mut p, mut r) = pair();
        let offer = r.offer(1, n(9)).unwrap();
        r.committed(offer, 1, n(9), true);
        let grant = p.incoming(offer, 2).unwrap();
        for now in (500..=delay).step_by(500) {
            let h = Health {
                seq: 1 + now as u32 / 500,
                direct: false,
            };
            p.health_issued(h, now);
            r.health(7, h, now, n(9));
        }
        assert!(
            r.incoming(grant, delay + 1, n(9)).is_some(),
            "ownedGRANT belongs same uninterruptedfallback, not recent4window"
        );
        let true_seq = 2 + delay as u32 / 500;
        p.health_issued(
            Health {
                seq: true_seq,
                direct: true,
            },
            delay + 2,
        );
        r.health(
            7,
            Health {
                seq: true_seq,
                direct: true,
            },
            delay + 2,
            n(3),
        );
        let revoke = p.start_revoke(n(50), delay + 3).unwrap();
        let base = r.incoming(revoke, delay + 4, n(4)).unwrap();
        for offset in (500..=delay).step_by(500) {
            let h = Health {
                seq: true_seq + offset as u32 / 500,
                direct: true,
            };
            p.health_issued(h, delay + offset + 4);
            r.health(7, h, delay + offset + 4, n(9));
        }
        p.incoming(base, delay * 2 + 5);
        assert_eq!(
            p.share(delay * 2 + 5),
            25,
            "outstandingfreshchallenge retains ownedtruecontext beyond4entrywindow"
        );
    }
}
#[test]
fn query_backoff_mismatch_observation_and_response_retry_are_bounded() {
    let mut r = Relay::new(n(1), Shares::CANDIDATE, Profile::MATCHED).unwrap();
    r.health(
        7,
        Health {
            seq: 1,
            direct: false,
        },
        0,
        n(2),
    );
    let q = r.profile_query(1, n(9)).unwrap();
    r.query_committed(&q, 1, n(9), false);
    assert!(r.profile_query(2, n(9)).is_some());
    r.query_committed(&q, 2, n(9), true);
    assert!(r.profile_query(3, n(9)).is_none());
    let old = Profile {
        rf_share: 40,
        ..Profile::MATCHED
    };
    r.profile_observed(reply(r.nonce, old));
    assert!(
        r.profile_query(1003, n(9)).is_none(),
        "observedlegacy40 isnot repeatedlyqueried"
    );
    assert!(r.offer(1003, n(9)).is_none());
    let (_, mut r, grant) = high();
    assert!(r.pending_response(4, n(9)).is_none());
    assert!(
        r.pending_response(1004, n(9)).is_none(),
        "successfulACKdoesnotcreateperiodictraffic"
    );
    let ack = r.incoming(grant, 1004, n(9)).unwrap();
    r.committed(ack, 1004, n(9), true);
    assert!(r.pending_response(1005, n(9)).is_none());
}
#[test]
fn lost_first_issued_health_refreshes_revoke_without_invalidating_delayed_ack() {
    let mut p = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    let mut r = Relay::new(n(1), Shares::CANDIDATE, Profile::MATCHED).unwrap();
    assert!(p.health_issued(
        Health {
            seq: 0,
            direct: true
        },
        0
    ));
    let lost_context = p.start_revoke(n(50), 1).unwrap();
    p.committed(lost_context, 1, true);
    for seq in 1..=10 {
        let now = u64::from(seq) * 500;
        let h = Health { seq, direct: true };
        assert!(p.health_issued(h, now));
        assert!(r.health(7, h, now, n(9)));
    }
    assert!(
        r.incoming(lost_context, 5001, n(4)).is_none(),
        "never accept unobserved true seq0"
    );
    let retry = p.retry_message(5001).unwrap();
    let Message::Revoke(c) = retry else { panic!() };
    assert_eq!(c.seq, 10);
    assert_eq!(c.nonce, n(50));
    p.committed(retry, 5001, true);
    let ack = r
        .incoming(retry, 5002, n(4))
        .expect("retry references received true HEALTH");
    r.committed(ack, 5002, n(9), true);
    let stable_nonce = r.nonce;
    for seq in 11..=20 {
        let now = u64::from(seq) * 500;
        let h = Health { seq, direct: true };
        assert!(p.health_issued(h, now));
        assert!(r.health(7, h, now, n(9)));
    }
    let newer_retry = p.retry_message(10001).unwrap();
    let Message::Revoke(newer) = newer_retry else {
        panic!()
    };
    assert_eq!(newer.seq, 20);
    assert_eq!(newer.nonce, c.nonce);
    p.committed(newer_retry, 10001, true);
    assert_eq!(r.incoming(newer_retry, 10002, n(8)), Some(ack));
    assert_eq!(
        r.nonce, stable_nonce,
        "same challenge retry must not rotate relay nonce"
    );
    let mut restarted = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    restarted.health_issued(
        Health {
            seq: 10,
            direct: true,
        },
        10003,
    );
    restarted.start_revoke(n(51), 10003).unwrap();
    restarted.incoming(ack, 10003);
    assert_eq!(
        restarted.share(10003),
        15,
        "same session/sequence ABA cannot match fresh restart challenge"
    );
    p.incoming(ack, 10003);
    assert_eq!(
        p.share(10003),
        25,
        "older owned BASE_ACK survives later HEALTH and refreshed retry"
    );
    assert!(p.health_issued(
        Health {
            seq: 21,
            direct: false
        },
        10500
    ));
    p.incoming(ack, 10501);
    assert_eq!(p.share(10501), 15, "phase flip invalidates challenge proof");
}
#[test]
fn completed_health_marker_requires_physical_phase_session_and_lease_freshness() {
    let mut p = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    let h0 = Health {
        seq: 0,
        direct: true,
    };
    p.health_issued(h0, 0);
    let Message::Revoke(c0) = p.start_revoke(n(50), 0).unwrap() else {
        panic!()
    };
    assert!(p.completed_revoke_reference(c0, 0).is_none());
    p.full_health_written(8, h0, 0);
    assert!(p.completed_health.is_none());
    p.full_health_written(7, h0, 0);
    assert_eq!(p.completed_revoke_reference(c0, 1999), Some(c0));
    assert!(p.completed_revoke_reference(c0, 2000).is_none());
    p.health_issued(
        Health {
            seq: 1,
            direct: true,
        },
        500,
    );
    assert_eq!(
        p.completed_revoke_reference(c0, 500),
        Some(c0),
        "issued future HEALTH must not advance the wire marker"
    );
    p.full_health_written(
        7,
        Health {
            seq: 1,
            direct: true,
        },
        510,
    );
    let c1 = Context { seq: 1, ..c0 };
    assert_eq!(p.completed_revoke_reference(c0, 511), Some(c1));
    p.health_issued(
        Health {
            seq: 2,
            direct: false,
        },
        600,
    );
    assert!(p.completed_health.is_none());
    assert!(p.completed_revoke_reference(c0, 600).is_none());
    p.full_health_written(7, h0, 601);
    assert!(p.completed_health.is_none());
    p.health_issued(
        Health {
            seq: 3,
            direct: true,
        },
        700,
    );
    let Message::Revoke(c3) = p.start_revoke(n(51), 700).unwrap() else {
        panic!()
    };
    p.full_health_written(
        7,
        Health {
            seq: 3,
            direct: true,
        },
        710,
    );
    assert!(p.completed_revoke_reference(c0, 710).is_none());
    assert_eq!(p.completed_revoke_reference(c3, 710), Some(c3));
    p.time(709);
    assert!(p.completed_health.is_none());
    assert!(p.revoke.is_none());
    let mut restarted = Primary::new(7, Shares::CANDIDATE, Profile::MATCHED).unwrap();
    restarted.health_issued(
        Health {
            seq: 3,
            direct: true,
        },
        711,
    );
    restarted.start_revoke(n(52), 711);
    assert!(restarted.completed_revoke_reference(c3, 712).is_none());
}
#[test]
fn root_actual_revoke_survives_five_second_paid_delay() {
    let (mut p, mut r, _) = high();
    let first = Health {
        seq: 2,
        direct: true,
    };
    assert!(p.health_issued(first, 10));
    assert!(r.health(7, first, 10, n(3)));
    let revoke = p.start_revoke(n(50), 11).unwrap();
    for seq in 3..=12 {
        let now = 10 + u64::from(seq - 2) * 500;
        let h = Health { seq, direct: true };
        assert!(p.health_issued(h, now));
        assert!(r.health(7, h, now, n(9)));
    }
    let ack = r
        .incoming(revoke, 5011, n(4))
        .expect("already accepted uninterrupted true context must retain delayed REVOKE");
    p.incoming(ack, 5012);
    assert_eq!(p.share(5012), 25);
}

#[test]
fn driver_retains_one_context_and_stops_after_each_complete_proof() {
    fn entropy() -> Option<Nonce> {
        static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(20);
        Nonce::new([NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst); 16])
    }
    let mut p = Driver::new(true, 7, Profile::MATCHED, entropy).unwrap();
    let mut r = Driver::new(false, 9, Profile::MATCHED, entropy).unwrap();
    assert_eq!(p.expected(), Profile::MATCHED);
    p.health(7, 0, true, 0);
    r.health(7, 0, true, 0);
    let revoke = p.prepare(1).unwrap();
    assert!(p.valid(revoke.wire(), 1));
    p.committed(revoke.wire(), 1, true);
    r.incoming(revoke.wire(), 2);
    let base = r.prepare(2).unwrap();
    assert!(r.valid(base.wire(), 2));
    r.committed(base.wire(), 2, true);
    p.incoming(base.wire(), 3);
    assert_eq!(p.peek_share(3), 25);
    let query = r.prepare(4).unwrap();
    assert_eq!(super::super::kind_of(query.wire()), Some(14));
    assert!(r.valid(query.wire(), 4));
    r.committed(query.wire(), 4, true);
    let nonce = Nonce::new(query.wire()[3..19].try_into().unwrap()).unwrap();
    r.incoming(&reply(nonce, Profile::MATCHED), 5);
    assert!(
        r.prepare(6).is_none(),
        "healthyprofileproofdoesnotforwarddataorcreateperiodicnegotiation"
    );
    p.health(7, 1, false, 500);
    r.health(7, 1, false, 500);
    let offer = r.prepare(501).unwrap();
    r.committed(offer.wire(), 501, true);
    p.incoming(offer.wire(), 502);
    assert_eq!(p.peek_share(502), 15);
    let grant = p.prepare(503).unwrap();
    p.committed(grant.wire(), 503, true);
    r.incoming(grant.wire(), 504);
    assert_eq!(r.peek_share(504), 50);
    let high = r.prepare(505).unwrap();
    r.committed(high.wire(), 505, true);
    p.incoming(high.wire(), 506);
    assert!(p.prepare(507).is_none());
    assert!(r.prepare(507).is_none());
    r.fail_closed();
    assert_eq!(r.peek_share(508), 35);
    assert!(r.prepare(508).is_none());
    assert!(!r.valid(high.wire(), 508));
}
#[test]
fn expected_profile_is_parameterized_not_the_prototype_constant() {
    let expected = Profile {
        overhead: 24,
        burst_ms: 80,
        gap_ms: 65,
        ..Profile::MATCHED
    };
    let mut r = Relay::new(n(1), Shares::CANDIDATE, expected).unwrap();
    r.health(
        7,
        Health {
            seq: 1,
            direct: false,
        },
        0,
        n(2),
    );
    r.profile_observed(reply(r.nonce, Profile::MATCHED));
    assert!(r.offer(1, n(9)).is_none());
    r.profile_observed(reply(r.nonce, expected));
    assert!(r.offer(2, n(9)).is_some());
}
