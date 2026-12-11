use super::*;

const CODE: &str = "7K3M-9QXA";
const WRONG: &str = "7K3M-9QXB";

/// Deliver frames to `to`, collecting what it sends back and saves.
fn deliver(to: &mut Exchange, sent: Vec<Vec<u8>>, now: u64) -> Effects {
    let mut out = Effects::default();
    for wire in sent {
        let e = to.receive(&wire, now);
        out.send.extend(e.send);
        if e.save.is_some() {
            out.save = e.save;
        }
    }
    out
}

fn stations(primary_url: &str) -> (Exchange, Exchange) {
    let mut p = Exchange::new(Side::Primary);
    p.start_with_code(CODE, primary_url, 0);
    (p, Exchange::new(Side::Rrls))
}

/// HELLO -> KEY -> CONFIRM -> DONE with the RRLS using `typed`.
fn run(
    p: &mut Exchange,
    r: &mut Exchange,
    typed: &str,
    at: u64,
) -> (Option<Bundle>, Option<Bundle>) {
    r.join(typed, Some("http://rrls.local:3000"), at).unwrap();
    let hello = r.poll(at, true).send;
    assert_eq!(hello.len(), 1);
    let key = deliver(p, hello, at + 1).send;
    let back = deliver(r, key, at + 2);
    assert!(back.save.is_none(), "the RRLS saves only on DONE");
    if !back.send.is_empty() {
        // A failed attempt is reported to the primary at once.
        deliver(p, back.send, at + 3);
        return (None, None);
    }
    let confirm = r.poll(at + 3, true).send;
    let done = deliver(p, confirm, at + 4);
    let saved_primary = done.save;
    let saved_rrls = deliver(r, done.send, at + 5).save;
    (saved_primary, saved_rrls)
}

#[test]
fn the_primary_shows_a_code_and_the_rrls_that_enters_it_gets_the_same_identity() {
    let (mut p, mut r) = stations("https://GroundStation.local:443/");
    let shown = p.view(0).unwrap();
    assert_eq!(shown.phase, Phase::ShowCode);
    assert_eq!(shown.code.as_deref(), Some(CODE));
    assert_eq!(shown.attempts_left, Some(MAX_ATTEMPTS as u8));
    // Entered in lower case without the hyphen.
    let (a, b) = run(&mut p, &mut r, "7k3m9qxa", 10);
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.seed, b.seed);
    assert_eq!(a.installation_id, b.installation_id);
    let (pa, pb) = (a.pairing_json(), b.pairing_json());
    assert_eq!(pa["station_id"], "primary");
    assert_eq!(pb["station_id"], "rrls");
    assert_eq!(pa["peers"][0]["urls"][0], "http://rrls.local:3000");
    assert_eq!(pb["peers"][0]["urls"][0], "https://groundstation.local");
    assert_eq!(
        (pb["scheme"].as_str(), pb["port"].as_u64()),
        (Some("http"), Some(3000))
    );
    let (pv, rv) = (p.view(20).unwrap(), r.view(20).unwrap());
    assert_eq!((pv.phase, rv.phase), (Phase::Saved, Phase::Saved));
    assert_eq!(pv.code, None, "a used code is gone");
    assert_eq!(rv.code, None, "the RRLS never shows a code");
    assert_eq!(rv.peer_url.as_deref(), Some("https://groundstation.local"));
    assert!(
        r.poll(30_000, true).send.is_empty(),
        "no traffic after saving"
    );
}

#[test]
fn a_used_code_is_single_use() {
    let (mut p, mut r) = stations("https://gs.local");
    let (a, _) = run(&mut p, &mut r, CODE, 0);
    assert!(a.is_some());
    // The same code from another RRLS gets no answer at all.
    let mut other = Exchange::new(Side::Rrls);
    other.join(CODE, Some("https://other.local"), 100).unwrap();
    let hello = other.poll(100, true).send;
    let reply = deliver(&mut p, hello, 101);
    assert!(reply.send.is_empty() && reply.save.is_none());
    // The saved attempt's lost DONE is still repeated on a CONFIRM retry.
    let confirm = r.poll(0, true).send;
    assert!(confirm.is_empty(), "the RRLS already saved");
}

#[test]
fn a_lost_done_is_repeated_and_saves_once() {
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = deliver(&mut p, hello.clone(), 1).send;
    // A retried HELLO gets the identical answer and is not a new attempt.
    assert_eq!(deliver(&mut p, hello, 2).send, key);
    assert_eq!(
        p.view(2).unwrap().attempts_left,
        Some(MAX_ATTEMPTS as u8 - 1)
    );
    deliver(&mut r, key, 3);
    let confirm = r.poll(4, true).send;
    let first = deliver(&mut p, confirm, 5);
    assert!(first.save.is_some());
    // DONE lost; the RRLS repeats CONFIRM.
    let confirm = r.poll(4 + RESEND_MS, true).send;
    let again = deliver(&mut p, confirm, 6 + RESEND_MS);
    assert!(again.save.is_none(), "saved once");
    assert_eq!(again.send.len(), 1);
    assert!(deliver(&mut r, again.send, 7 + RESEND_MS).save.is_some());
}

#[test]
fn a_wrong_code_fails_on_both_sides_without_leaking_the_identity() {
    let (mut p, mut r) = stations("https://gs.local");
    r.join(WRONG, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = deliver(&mut p, hello, 1).send;
    assert_eq!(key.len(), 1);
    // The primary's answer never carries the seed in the clear.
    let State::Offer(offer) = &p.state else {
        panic!("primary offer")
    };
    let seed = offer.attempts[0].bundle.seed;
    assert!(!key[0].windows(32).any(|w| w == seed));
    let back = deliver(&mut r, key, 2);
    assert!(back.save.is_none());
    let view = r.view(2).unwrap();
    assert_eq!(view.phase, Phase::Failed);
    assert!(view.message.contains("did not match"));
    let State::Join(join) = &r.state else {
        panic!("rrls join")
    };
    assert!(
        join.bundle.is_none() && join.spake.is_none(),
        "nothing kept"
    );
    assert!(r.poll(10_000, true).send.is_empty(), "no further requests");
    // The RRLS reports the failure; the primary counts it and saves nothing.
    assert_eq!(back.send.len(), 1);
    assert!(deliver(&mut p, back.send, 3).save.is_none());
    let pv = p.view(3).unwrap();
    assert_eq!(pv.phase, Phase::ShowCode);
    assert_eq!(pv.attempts_left, Some(MAX_ATTEMPTS as u8 - 1));
    assert!(pv.message.contains("2 tries left"));
    // The right code still works on the next attempt.
    let mut r = Exchange::new(Side::Rrls);
    let (a, b) = run(&mut p, &mut r, CODE, 10);
    assert!(a.is_some() && b.is_some());
}

#[test]
fn repeated_wrong_codes_void_the_code() {
    let (mut p, _) = stations("https://gs.local");
    for attempt in 0..MAX_ATTEMPTS as u64 {
        let mut r = Exchange::new(Side::Rrls);
        assert_eq!(run(&mut p, &mut r, WRONG, attempt * 10), (None, None));
    }
    let pv = p.view(100).unwrap();
    assert_eq!(pv.phase, Phase::Failed);
    assert_eq!(pv.code, None);
    assert_eq!(pv.attempts_left, Some(0));
    assert!(!p.active(100));
    // Even the right code is refused now: the window is closed.
    let mut r = Exchange::new(Side::Rrls);
    r.join(CODE, None, 200).unwrap();
    let hello = r.poll(200, true).send;
    assert!(deliver(&mut p, hello, 201).send.is_empty());
}

#[test]
fn unanswered_attempts_also_use_up_the_code() {
    // A relay that sends HELLOs and never reports back still gets only
    // MAX_ATTEMPTS answers per code.
    let (mut p, _) = stations("https://gs.local");
    let mut answered = 0;
    for i in 0..10u64 {
        let mut r = Exchange::new(Side::Rrls);
        r.join(WRONG, None, i).unwrap();
        let hello = r.poll(i, true).send;
        answered += deliver(&mut p, hello, i).send.len();
    }
    assert_eq!(answered, MAX_ATTEMPTS);
    assert_eq!(p.view(20).unwrap().attempts_left, Some(0));
}

#[test]
fn the_code_expires_with_the_window() {
    let (mut p, _) = stations("https://gs.local");
    let view = p.view(WINDOW_MS).unwrap();
    assert_eq!(view.phase, Phase::Failed);
    assert_eq!(view.code, None);
    assert!(view.message.contains("expired"));
    let mut r = Exchange::new(Side::Rrls);
    r.join(CODE, None, WINDOW_MS).unwrap();
    let hello = r.poll(WINDOW_MS, true).send;
    assert!(deliver(&mut p, hello, WINDOW_MS).send.is_empty());
    // The RRLS gives up on its own after JOIN_MS.
    let view = r.view(WINDOW_MS + JOIN_MS).unwrap();
    assert_eq!(view.phase, Phase::Failed);
    assert!(view.message.contains("No answer"));
    assert!(r.poll(WINDOW_MS + JOIN_MS, true).send.is_empty());
    // A new window has a new code.
    p.start(Some("https://gs.local"), WINDOW_MS + 1).unwrap();
    assert_ne!(p.view(WINDOW_MS + 2).unwrap().code.as_deref(), Some(CODE));
}

/// A relay in the middle runs its own primary towards the RRLS and its own
/// RRLS towards the primary, each with a guessed code.
#[test]
fn a_relay_in_the_middle_without_the_code_gets_nothing() {
    let (mut p, mut r) = stations("https://gs.local");
    let mut fake_primary = Exchange::new(Side::Primary);
    fake_primary.start_with_code(WRONG, "https://gs.local", 0);
    let mut fake_rrls = Exchange::new(Side::Rrls);
    fake_rrls
        .join(WRONG, Some("http://rrls.local:3000"), 0)
        .unwrap();

    r.join(CODE, Some("http://rrls.local:3000"), 0).unwrap();
    let hello = r.poll(0, true).send;
    // The relay answers the RRLS itself ...
    let forged_key = deliver(&mut fake_primary, hello, 1).send;
    let rrls_back = deliver(&mut r, forged_key, 2);
    assert!(rrls_back.save.is_none());
    assert_eq!(r.view(2).unwrap().phase, Phase::Failed);
    // ... and talks to the primary with its own key.
    let fake_hello = fake_rrls.poll(0, true).send;
    let key = deliver(&mut p, fake_hello, 3).send;
    let fake_back = deliver(&mut fake_rrls, key, 4);
    assert!(fake_back.save.is_none());
    let State::Join(join) = &fake_rrls.state else {
        panic!("join")
    };
    assert!(join.bundle.is_none(), "the sealed identity does not open");
    assert!(
        fake_rrls.poll(5, true).send.is_empty(),
        "no CONFIRM to send"
    );
    // A forged CONFIRM cannot make the primary save.
    let State::Offer(offer) = &p.state else {
        panic!("offer")
    };
    let nonce = offer.attempts[0].nonce;
    assert!(
        p.receive(&frame(CONFIRM, &nonce, &[&[0u8; 64]]), 6)
            .save
            .is_none()
    );
    assert_eq!(p.view(6).unwrap().phase, Phase::ShowCode);
}

#[test]
fn swapped_or_substituted_messages_are_detected() {
    // A valid SPAKE2 message from a station without the code, put in
    // place of the RRLS's message in flight.
    let mut outsider = Exchange::new(Side::Rrls);
    outsider.join(WRONG, None, 0).unwrap();
    let foreign = outsider.poll(0, true).send.remove(0);
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let mut hello = r.poll(0, true).send.remove(0);
    hello[20..20 + SPAKE_MSG].copy_from_slice(&foreign[20..20 + SPAKE_MSG]);
    let key = deliver(&mut p, vec![hello], 1).send;
    assert_eq!(key.len(), 1, "the primary answers: it cannot tell");
    let back = deliver(&mut r, key, 2);
    assert_eq!(r.view(2).unwrap().phase, Phase::Failed);
    assert!(back.save.is_none());

    // The same for the primary's message.
    let mut fake_primary = Exchange::new(Side::Primary);
    fake_primary.start_with_code(WRONG, "https://gs.local", 0);
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    let foreign = deliver(&mut fake_primary, hello.clone(), 1).send.remove(0);
    let mut key = deliver(&mut p, hello, 1).send.remove(0);
    key[20..20 + SPAKE_MSG].copy_from_slice(&foreign[20..20 + SPAKE_MSG]);
    assert!(deliver(&mut r, vec![key], 2).save.is_none());
    assert_eq!(r.view(2).unwrap().phase, Phase::Failed);

    // A message that is not a SPAKE2 message gets no answer and costs no try.
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let mut hello = r.poll(0, true).send.remove(0);
    hello[20] ^= 0xff;
    assert!(deliver(&mut p, vec![hello], 1).send.is_empty());
    assert_eq!(p.view(1).unwrap().attempts_left, Some(MAX_ATTEMPTS as u8));

    // Keys swapped between two concurrent attempts (two RRLS, one code).
    let (mut p, mut r1) = stations("https://gs.local");
    let mut r2 = Exchange::new(Side::Rrls);
    r1.join(CODE, None, 0).unwrap();
    r2.join(CODE, None, 0).unwrap();
    let h1 = r1.poll(0, true).send;
    let h2 = r2.poll(0, true).send;
    let mut k1 = deliver(&mut p, h1, 1).send.remove(0);
    let k2 = deliver(&mut p, h2, 1).send.remove(0);
    // Give r1 the body meant for r2 under r1's nonce.
    k1.truncate(20);
    k1.extend_from_slice(&k2[20..]);
    assert!(deliver(&mut r1, vec![k1], 2).save.is_none());
    assert_eq!(r1.view(2).unwrap().phase, Phase::Failed);

    // A tampered sealed identity.
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    let mut key = deliver(&mut p, hello, 1).send.remove(0);
    *key.last_mut().unwrap() ^= 1;
    deliver(&mut r, vec![key], 2);
    assert_eq!(r.view(2).unwrap().phase, Phase::Failed);
}

#[test]
fn cancel_tells_the_other_station_and_nothing_is_saved() {
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    deliver(&mut p, hello, 1);
    let abort = p.cancel().send;
    assert_eq!(abort.len(), 1);
    assert!(p.view(2).is_none());
    deliver(&mut r, abort, 2);
    assert_eq!(r.view(2).unwrap().phase, Phase::Failed);
    // The RRLS cancelling counts as a failed attempt on the primary.
    let (mut p, mut r) = stations("https://gs.local");
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    deliver(&mut p, hello, 1);
    deliver(&mut p, r.cancel().send, 2);
    assert_eq!(
        p.view(2).unwrap().attempts_left,
        Some(MAX_ATTEMPTS as u8 - 1)
    );
    assert!(p.view(2).unwrap().message.contains("could not use"));
}

#[test]
fn roles_are_fixed_the_primary_shows_and_the_rrls_enters() {
    let mut p = Exchange::new(Side::Primary);
    let mut r = Exchange::new(Side::Rrls);
    assert!(r.start(None, 0).is_err());
    assert!(p.join(CODE, None, 0).is_err());
    assert!(r.join("not a code!", None, 0).is_err());
    assert!(r.view(0).is_none(), "a malformed code opens nothing");
    p.start(None, 0).unwrap();
    assert!(p.start(None, 1).is_err(), "one window at a time");
    let code = p.view(1).unwrap().code.unwrap();
    assert!(Code::parse(&code).is_ok());
}

#[test]
fn pairing_completes_with_no_url_on_either_side() {
    let mut p = Exchange::new(Side::Primary);
    p.start_with_code(CODE, "", 0);
    let mut r = Exchange::new(Side::Rrls);
    r.join_origin(Code::parse(CODE).unwrap(), String::new(), 0)
        .unwrap();
    let hello = r.poll(0, true).send;
    let key = deliver(&mut p, hello, 1).send;
    assert!(deliver(&mut r, key, 2).send.is_empty());
    let confirm = r.poll(3, true).send;
    let done = deliver(&mut p, confirm, 4);
    let saved = done.save.unwrap();
    assert!(deliver(&mut r, done.send, 5).save.is_some());
    let json = saved.pairing_json();
    assert_eq!(json["peers"][0]["urls"], serde_json::json!([]));
    assert!(matches!(json["scheme"].as_str(), Some("https" | "http")));
    assert!(json["port"].as_u64().is_some_and(|p| p > 0));
    assert_eq!(r.view(6).unwrap().peer_url, None);
}

#[test]
fn retired_compare_frames_are_taken_from_the_inbox_and_ignored() {
    let mut legacy = b"SP\x01".to_vec();
    legacy.push(1);
    legacy.extend([7u8; 16 + 32]);
    assert!(
        recognizes(&legacy),
        "drained, never left for the settings worker"
    );
    let (mut p, _) = stations("https://gs.local");
    assert!(p.receive(&legacy, 1).send.is_empty());
    assert_eq!(p.view(1).unwrap().attempts_left, Some(MAX_ATTEMPTS as u8));
}

#[test]
fn closed_window_and_garbage_are_ignored() {
    let mut p = Exchange::new(Side::Primary);
    let mut r = Exchange::new(Side::Rrls);
    r.join(CODE, None, 0).unwrap();
    let hello = r.poll(0, true).send;
    assert!(
        deliver(&mut p, hello.clone(), 1).send.is_empty(),
        "no window on the primary"
    );
    assert!(
        r.poll(1, false).send.is_empty(),
        "no radio link, no traffic"
    );
    assert!(
        r.poll(1, true).send.is_empty(),
        "resend waits for the interval"
    );
    assert_eq!(r.poll(RESEND_MS, true).send, hello);
    p.start_with_code(CODE, "https://gs.local", 0);
    for junk in [&b"SP\x02"[..], b"SP\x02\x01short", &[0u8; 600]] {
        assert!(p.receive(junk, 1).send.is_empty());
    }
    // Malformed HELLOs do not use up attempts.
    let mut bad = hello[0].clone();
    bad.push(0);
    assert!(p.receive(&bad, 1).send.is_empty());
    assert_eq!(p.view(1).unwrap().attempts_left, Some(MAX_ATTEMPTS as u8));
}

#[test]
fn advertised_lan_origins_are_valid_https_origins() {
    assert_eq!(
        lan_origin("192.168.3.7".parse().unwrap(), ("https", 443)),
        "https://192.168.3.7"
    );
    assert_eq!(
        lan_origin("10.0.0.2".parse().unwrap(), ("http", 3000)),
        "http://10.0.0.2:3000"
    );
    assert_eq!(
        lan_origin("fe80::1".parse().unwrap(), ("https", 8443)),
        "https://[fe80::1]:8443"
    );
    let advertised = advertised_origin();
    assert!(advertised.is_empty() || origin(&advertised).as_deref() == Ok(advertised.as_str()));
    assert!(
        message_and_url(&[&[1u8; 33][..], &[0]].concat()).is_some(),
        "empty URL field"
    );
    assert!(message_and_url(&[&[1u8; 33][..], &[3], b"bad"].concat()).is_none());
}

#[test]
fn origins_match_the_provisioning_tool() {
    assert_eq!(
        origin("https://GroundStation.local:443/").unwrap(),
        "https://groundstation.local"
    );
    assert_eq!(
        origin("http://RRLS.local:3000").unwrap(),
        "http://rrls.local:3000"
    );
    assert_eq!(
        origin("http://[FE80::1]:8080").unwrap(),
        "http://[fe80::1]:8080"
    );
    for bad in [
        "http://host:invalid",
        "ftp://host",
        "https://user:secret@host",
        "https://host/api",
        "https://host?token=secret",
        "https://host/#fragment",
        "https://",
        "https://host:0",
    ] {
        assert!(origin(bad).is_err(), "{bad}");
    }
    assert_eq!(scheme_port("http://rrls.local:3000"), ("http".into(), 3000));
    assert_eq!(scheme_port("https://gs.local"), ("https".into(), 443));
    assert_eq!(scheme_port("http://[fe80::1]"), ("http".into(), 80));
    assert_eq!(scheme_port("http://[fe80::1]:81"), ("http".into(), 81));
    let id = installation_id([0xab; 16]);
    assert_eq!(id.len(), INSTALLATION_LEN);
    assert_eq!(&id[14..15], "4");
}
