//! Background frames (the recovery search sync) are the lowest traffic on the
//! link: below settings documents, telemetry and voice, and never in their way.
use super::*;

const SEARCH: &[u8] = b"RS\x01search-sync-frame";

fn data(mesh: &mut Mesh, tag: u8, now: u64) {
    mesh.enqueue(
        Outgoing {
            command: false,
            bytes: encode(DOWN_DATA, &[0xEE, tag, 1, 2, 3]),
        },
        128,
        now,
    );
}

fn kinds(sent: &[Outgoing]) -> Vec<u8> {
    sent.iter().filter_map(|o| kind_of(&o.bytes)).collect()
}

fn background(o: &Outgoing) -> bool {
    decode(&o.bytes).is_some_and(|(kind, body)| kind == SETTINGS && body == SEARCH)
}

fn link(with_background: bool) -> Mesh {
    let mut mesh = Mesh::new(Role::Primary, 7);
    mesh.authenticated_settings_peer(0);
    mesh.voice_enabled = true;
    mesh.relay_seen = Some(0);
    if with_background {
        assert!(!mesh.background_busy(0));
        assert!(mesh.queue_background(SEARCH, 0));
        assert!(!mesh.queue_background(SEARCH, 0), "one at a time");
    }
    mesh
}

/// Keeps the link busy with telemetry and live voice beside a settings
/// document; returns what was sent, in order.
fn run(mesh: &mut Mesh) -> Vec<Outgoing> {
    let mut sent = Vec::new();
    // A queued background frame never refuses a settings document.
    assert!(mesh.queue_settings(b"MS\x01mission-settings", 0));
    for now in (0..2_000u64).step_by(50) {
        if now % 100 == 0 {
            data(mesh, (now / 100) as u8, now);
        }
        if now % 200 == 0 {
            mesh.queue_voice(&[(now / 200) as u8; 40], now);
        }
        sent.extend(mesh.pop(now));
    }
    // Drained, voice just sent.
    while let Some(frame) = mesh.pop(2_000) {
        sent.push(frame);
    }
    sent
}

#[test]
fn background_frames_wait_behind_everything_including_voice() {
    let mut plain = link(false);
    let mut with = link(true);
    let without_background = run(&mut plain);
    let sent = run(&mut with);
    assert!(with.background_busy(2_000), "voice is live");
    // Nothing else changed (the settings document included): the same frames
    // in the same order, none of them the background frame.
    assert!(!sent.iter().any(background), "{:?}", kinds(&sent));
    assert_eq!(kinds(&sent), kinds(&without_background));
    assert!(kinds(&sent).contains(&VOICE) && kinds(&sent).contains(&DOWN_DATA));
    assert!(
        kinds(&sent).contains(&SETTINGS),
        "the settings document went"
    );
    assert!(with.pop(2_500).is_none(), "voice is still live");
    // Quiet air: now it goes.
    let quiet = 1_900 + BACKGROUND_VOICE_QUIET_MS;
    assert!(!with.background_busy(quiet));
    assert!(with.pop(quiet).is_some_and(|f| background(&f)));
}

#[test]
fn a_full_queue_refuses_background_and_evicts_it_first() {
    let mut mesh = Mesh::new(Role::Primary, 7);
    assert!(mesh.queue_background(SEARCH, 0));
    for tag in 0..MAX_FRAMES as u8 {
        data(&mut mesh, tag, 0);
    }
    // Room was needed: the background frame went, the telemetry stayed.
    assert_eq!(mesh.queue.len(), MAX_FRAMES);
    assert!(
        !mesh
            .queue
            .iter()
            .any(|q| q.settings_origin == SettingsOrigin::Background)
    );
    // It never pushes anything out to get in.
    assert!(!mesh.queue_background(SEARCH, 0));
    assert_eq!(mesh.queue.len(), MAX_FRAMES);
}

#[test]
fn an_rrls_sends_background_only_while_it_hears_the_primary() {
    let mut rr = Mesh::new(Role::Rrls, 9);
    assert!(!rr.queue_background(SEARCH, 0), "no primary heard");
    assert!(
        !rr.queue_background(b"MS\x01other", 0),
        "only search frames"
    );
}
