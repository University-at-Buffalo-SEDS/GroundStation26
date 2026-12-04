//! `GET /api/station/pairing` (and the start/join/cancel/unpair replies, which
//! return the same status): the primary showing its one-time code (to an
//! administrator, and without the code to anyone else), the RRLS using an
//! entered code, a failed attempt, and a saved pairing.

use super::*;
use crate::station_pairing::exchange::{Bundle, Exchange, Side};
use crate::station_pairing::manage::{self, StatusInput, status_from};

fn input(rrls: bool, exchange: Option<crate::station_pairing::exchange::View>) -> StatusInput {
    StatusInput {
        rrls,
        configured: None,
        loaded: Ok(None),
        boot: Some(None),
        exchange,
        radio_available: true,
        primary_link: rrls.then(
            || json!({"connected": true, "available": false, "reason": "station is not paired"}),
        ),
    }
}
fn body(input: StatusInput, can_manage: bool) -> Value {
    serde_json::to_value(status_from(input, can_manage)).unwrap()
}

pub(super) fn station_pairing(root: &Path, out: &mut Fixtures) {
    const CODE: &str = "7K3M-9QXA";
    out.add(
        "station-pairing/primary-unpaired",
        body(input(false, None), true),
    );
    let mut primary = Exchange::new(Side::Primary);
    primary.start_with_code(CODE, "https://gs.local", 0);
    out.add(
        "station-pairing/primary-show-code",
        body(input(false, primary.view(25_000)), true),
    );
    out.add(
        "station-pairing/primary-show-code-viewer",
        body(input(false, primary.view(25_000)), false),
    );

    // An RRLS waiting for the primary's answer, then a mistyped code.
    let mut rrls = Exchange::new(Side::Rrls);
    rrls.join(CODE, Some("http://rrls.local:3000"), 0).unwrap();
    out.add(
        "station-pairing/rrls-joining",
        body(input(true, rrls.view(4_000)), true),
    );
    let mut wrong = Exchange::new(Side::Rrls);
    wrong
        .join("7K3M-9QXB", Some("http://rrls.local:3000"), 30_000)
        .unwrap();
    let hello = wrong.poll(30_000, true).send;
    for frame in hello {
        for key in primary.receive(&frame, 30_001).send {
            for abort in wrong.receive(&key, 30_002).send {
                primary.receive(&abort, 30_003);
            }
        }
    }
    out.add(
        "station-pairing/rrls-failed",
        body(input(true, wrong.view(30_002)), true),
    );
    out.add(
        "station-pairing/primary-attempt-failed",
        body(input(false, primary.view(30_003)), true),
    );

    // The right code: both save; the primary's saved status.
    let hello = rrls.poll(40_000, true).send;
    let key: Vec<_> = hello
        .iter()
        .flat_map(|f| primary.receive(f, 40_001).send)
        .collect();
    for frame in key {
        rrls.receive(&frame, 40_002);
    }
    let confirm = rrls.poll(40_003, true).send;
    let done = primary.receive(&confirm[0], 40_004);
    assert!(done.save.is_some());
    // A fixed identity so the fingerprint is stable.
    let dir = root.join("station-pairing-fixture");
    manage::save(
        &dir,
        &Bundle {
            side: Side::Primary,
            seed: [7; 32],
            installation_id: "0b8f1c7e-3c1d-4d6a-9a52-2f9a3c3f8e11".into(),
            own_url: "https://gs.local".into(),
            peer_url: "http://rrls.local:3000".into(),
        },
    )
    .unwrap();
    let file = dir.join("pairing.json");
    out.add(
        "station-pairing/primary-saved",
        body(
            StatusInput {
                configured: Some((file.clone(), true)),
                loaded: crate::station_pairing::Pairing::from_file(&file).map(Some),
                ..input(false, primary.view(40_005))
            },
            true,
        ),
    );
}
