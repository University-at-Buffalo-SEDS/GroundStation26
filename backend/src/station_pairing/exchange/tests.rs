use super::*;

fn pump(from: &mut Exchange, to: &mut Exchange, sent: Vec<Vec<u8>>, now: u64) -> Effects {
    let mut out = Effects::default();
    for wire in sent {
        let e = to.receive(&wire, now);
        out.send.extend(e.send);
        if e.save.is_some() {
            out.save = e.save;
        }
    }
    let _ = from;
    out
}

fn run_to_codes(p: &mut Exchange, r: &mut Exchange) {
    p.start(Some("https://GroundStation.local:443/"), 0)
        .unwrap();
    r.start(Some("http://rrls.local:3000"), 0).unwrap();
    let hello = r.poll(0, true).send;
    assert_eq!(hello.len(), 1);
    let key = pump(r, p, hello, 1).send;
    let reveal = pump(p, r, key, 2).send;
    assert!(
        reveal.is_empty(),
        "RRLS reveals on its next request, not as a reply"
    );
    let reveal = r.poll(3, true).send;
    let bundle = pump(r, p, reveal, 4).send;
    assert!(pump(p, r, bundle, 5).send.is_empty());
}

#[test]
fn pairing_completes_with_no_url_on_either_side() {
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    p.start_origin(String::new(), 0).unwrap();
    r.start_origin(String::new(), 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = pump(&mut r, &mut p, hello, 1).send;
    assert!(pump(&mut p, &mut r, key, 2).send.is_empty());
    let reveal = r.poll(3, true).send;
    let bundle = pump(&mut r, &mut p, reveal, 4).send;
    assert!(pump(&mut p, &mut r, bundle, 5).send.is_empty());
    let (pv, rv) = (p.view(6).unwrap(), r.view(6).unwrap());
    assert_eq!(pv.phase, Phase::Compare);
    assert_eq!(pv.code, rv.code);
    assert_eq!((pv.peer_url, rv.peer_url), (None, None));
    let code = pv.code.unwrap();
    r.confirm(&code, 7).unwrap();
    let confirm = r.poll(8, true).send;
    pump(&mut r, &mut p, confirm, 9);
    let saved = p.confirm(&code, 10).unwrap().save.unwrap();
    let json = saved.pairing_json();
    assert_eq!(json["peers"][0]["urls"], serde_json::json!([]));
    assert!(matches!(json["scheme"].as_str(), Some("https" | "http")));
    assert!(json["port"].as_u64().is_some_and(|p| p > 0));
}

#[test]
fn a_station_without_a_url_still_learns_the_peer_url_bound_in_the_code() {
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    p.start_origin("https://192.168.3.7".into(), 0).unwrap();
    r.start_origin(String::new(), 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = pump(&mut r, &mut p, hello, 1).send;
    pump(&mut p, &mut r, key, 2);
    let reveal = r.poll(3, true).send;
    let bundle = pump(&mut r, &mut p, reveal, 4).send;
    pump(&mut p, &mut r, bundle, 5);
    assert_eq!(
        r.view(6).unwrap().peer_url.as_deref(),
        Some("https://192.168.3.7")
    );
    assert_eq!(p.view(6).unwrap().peer_url, None);
    assert_eq!(p.view(6).unwrap().code, r.view(6).unwrap().code);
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
        key_and_url(&[&[1u8; 32][..], &[0]].concat()).is_some(),
        "empty URL field"
    );
    assert!(key_and_url(&[&[1u8; 32][..], &[3], b"bad"].concat()).is_none());
}

#[test]
fn both_sides_show_the_same_code_and_save_matching_bundles_only_after_both_confirm() {
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    run_to_codes(&mut p, &mut r);
    let (pv, rv) = (p.view(6).unwrap(), r.view(6).unwrap());
    assert_eq!(pv.phase, Phase::Compare);
    assert_eq!(rv.phase, Phase::Compare);
    assert!(pv.code.is_some());
    assert_eq!(pv.code, rv.code);
    assert_eq!(pv.peer_url.as_deref(), Some("http://rrls.local:3000"));
    assert_eq!(rv.peer_url.as_deref(), Some("https://groundstation.local"));
    let code = pv.code.unwrap();
    assert!(r.confirm("000 000x", 7).is_err() || code == "000 000");
    // RRLS confirms first: the primary must not save until its own admin confirms.
    assert!(r.confirm(&code, 7).unwrap().save.is_none());
    let confirm = r.poll(8, true).send;
    let e = pump(&mut r, &mut p, confirm, 9);
    assert!(e.save.is_none() && e.send.is_empty());
    assert!(p.view(9).unwrap().peer_confirmed);
    let saved_primary = p.confirm(&code, 10).unwrap().save.unwrap();
    // The RRLS retries CONFIRM and receives DONE.
    let confirm = r.poll(8 + RESEND_MS, true).send;
    let done = pump(&mut r, &mut p, confirm, 8 + RESEND_MS).send;
    assert_eq!(done.len(), 1);
    let saved_rrls = pump(&mut p, &mut r, done, 9 + RESEND_MS).save.unwrap();
    assert_eq!(saved_primary.seed, saved_rrls.seed);
    assert_eq!(saved_primary.installation_id, saved_rrls.installation_id);
    let a = saved_primary.pairing_json();
    let b = saved_rrls.pairing_json();
    assert_eq!(a["station_id"], "primary");
    assert_eq!(b["station_id"], "rrls");
    assert_eq!(a["peers"][0]["urls"][0], "http://rrls.local:3000");
    assert_eq!(b["peers"][0]["urls"][0], "https://groundstation.local");
    assert_eq!(a["scheme"], "https");
    assert_eq!(a["port"], 443);
    assert_eq!(b["scheme"], "http");
    assert_eq!(b["port"], 3000);
    assert_eq!(r.view(20).unwrap().phase, Phase::Saved);
    assert!(
        r.poll(30_000, true).send.is_empty(),
        "no traffic after saving"
    );
}

#[test]
fn primary_confirm_first_saves_when_the_rrls_proof_arrives() {
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    run_to_codes(&mut p, &mut r);
    let code = p.view(6).unwrap().code.unwrap();
    assert!(p.confirm(&code, 6).unwrap().save.is_none());
    assert_eq!(p.view(6).unwrap().phase, Phase::AwaitingPeer);
    r.confirm(&code, 7).unwrap();
    let confirm = r.poll(7, true).send;
    let e = pump(&mut r, &mut p, confirm, 8);
    assert!(e.save.is_some());
    assert!(pump(&mut p, &mut r, e.send, 9).save.is_some());
}

#[test]
fn wrong_code_cancel_and_expiry_save_nothing() {
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    run_to_codes(&mut p, &mut r);
    let code = p.view(6).unwrap().code.unwrap();
    let wrong = if code == "123 456" {
        "654 321"
    } else {
        "123 456"
    };
    assert!(p.confirm(wrong, 6).is_err());
    assert!(!p.view(6).unwrap().local_confirmed);
    // Cancel on the primary tells the RRLS, which then never saves.
    let abort = p.cancel().send;
    assert_eq!(abort.len(), 1);
    pump(&mut p, &mut r, abort, 7);
    assert_eq!(r.view(7).unwrap().phase, Phase::Failed);
    assert!(r.confirm(&code, 8).is_err());
    // Expiry.
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    run_to_codes(&mut p, &mut r);
    let code = p.view(6).unwrap().code.unwrap();
    assert_eq!(p.view(WINDOW_MS).unwrap().phase, Phase::Failed);
    assert!(p.confirm(&code, WINDOW_MS).is_err());
    assert!(r.poll(WINDOW_MS, true).send.is_empty());
}

#[test]
fn a_relay_cannot_substitute_keys_or_forge_confirmation() {
    // The RRLS's reveal must match its earlier commitment.
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    p.start(Some("https://gs.local"), 0).unwrap();
    r.start(Some("https://rrls.local"), 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = pump(&mut r, &mut p, hello, 1).send;
    pump(&mut p, &mut r, key, 2);
    let mut reveal = r.poll(3, true).send.remove(0);
    reveal[20] ^= 1; // substitute the RRLS public key
    assert!(pump(&mut r, &mut p, vec![reveal], 4).send.is_empty());
    assert_eq!(p.view(4).unwrap().phase, Phase::Failed);
    assert!(p.view(4).unwrap().code.is_none());

    // A tampered bundle never yields a code on the RRLS.
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    p.start(Some("https://gs.local"), 0).unwrap();
    r.start(Some("https://rrls.local"), 0).unwrap();
    let hello = r.poll(0, true).send;
    let key = pump(&mut r, &mut p, hello, 1).send;
    pump(&mut p, &mut r, key, 2);
    let reveal = r.poll(3, true).send;
    let mut bundle = pump(&mut r, &mut p, reveal, 4).send.remove(0);
    *bundle.last_mut().unwrap() ^= 1;
    pump(&mut p, &mut r, vec![bundle], 5);
    assert!(r.view(5).unwrap().code.is_none());

    // An unsigned CONFIRM cannot make the primary save.
    let (mut p, mut r) = (Exchange::new(Side::Primary), Exchange::new(Side::Rrls));
    run_to_codes(&mut p, &mut r);
    let code = p.view(6).unwrap().code.unwrap();
    p.confirm(&code, 6).unwrap();
    let nonce = p.session.as_ref().unwrap().nonce;
    let forged = frame(CONFIRM, &nonce, &[&[0u8; 64]]);
    assert!(p.receive(&forged, 7).save.is_none());
    // A second RRLS cannot take over an owned window.
    let mut other = Exchange::new(Side::Rrls);
    other.start(Some("https://other.local"), 0).unwrap();
    let hello = other.poll(0, true).send;
    assert!(pump(&mut other, &mut p, hello, 8).send.is_empty());
}

#[test]
fn closed_window_and_garbage_are_ignored() {
    let mut p = Exchange::new(Side::Primary);
    let mut r = Exchange::new(Side::Rrls);
    r.start(Some("https://rrls.local"), 0).unwrap();
    let hello = r.poll(0, true).send;
    assert!(
        pump(&mut r, &mut p, hello.clone(), 1).send.is_empty(),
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
    p.start(Some("https://gs.local"), 0).unwrap();
    for junk in [&b"SP\x01"[..], b"SP\x01\x01short", &[0u8; 600]] {
        assert!(p.receive(junk, 1).send.is_empty());
    }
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
