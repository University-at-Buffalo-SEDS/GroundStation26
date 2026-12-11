//! Host control, owed settings, restart clocks, operating modes, settings bounds and hand-back basics.

use super::*;

/// Faithful fullnet boot: the primary's first tick came after its 8 s
/// startup modem check, and the relay loss gap counted from mesh creation
/// asked for the RRLS relay at once (no direct AV-bay frame for 7.4 s)
/// while RF was already audible. The gap now runs from the first tick.
#[test]
fn the_primary_does_not_ask_for_the_relay_at_its_first_tick_after_a_slow_boot() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    let origin = mesh.clock_origin_ms;
    mesh.tick(origin + 8_000);
    assert!(!mesh.fallback, "no relay request at the first tick");
    mesh.tick(origin + 8_000 + LOSS_MS - 1);
    assert!(!mesh.fallback);
    mesh.tick(origin + 8_000 + LOSS_MS);
    assert!(
        mesh.fallback,
        "still requested when the AV bay stays silent for LOSS_MS"
    );
}
#[test]
fn host_control_is_bounded_independent_and_retains_serial_ownership() {
    let mut payload = vec![0; 132];
    payload[..4].copy_from_slice(b"CP\x01\x00");
    let mut mesh = Mesh::new(Role::Primary, 1);
    assert!(mesh.queue_command_proxy(&payload, 0));
    assert!(!mesh.queue_command_proxy(&payload, 0));
    let control = mesh.begin_transmission(0).unwrap();
    assert!(control.closes_packet_batch());
    assert!(!control.is_receipt());
    let original = control.frame().bytes.clone();
    mesh.clear();
    assert!(mesh.finish_transmission(control, false).is_none());
    let retry = mesh.begin_transmission(1).unwrap();
    assert_eq!(retry.frame().bytes, original);
    mesh.finish_transmission(retry, true);
    assert_eq!(mesh.bytes, 0);
    for _ in 0..10 {
        mesh.incoming(true, &encode(HOST_CONTROL, &payload), 2);
    }
    assert_eq!(mesh.command_proxy_inbox.len(), 4);
    assert!(mesh.take_command_proxy().is_some());
    assert!(mesh.queue_command_proxy(&payload, 3));
    assert!(!mesh.queue_command_proxy(&vec![0; 257], 3));
}
pub(super) fn host_control_payload(tag: u8) -> Vec<u8> {
    let mut payload = vec![tag; 132];
    payload[..4].copy_from_slice(b"CP\x01\x00");
    payload
}
/// rrls_idle fullnet I4: the primary queued 28 signed replies and wrote 12.
/// It writes this lane only when no SDK control is queued, which in idle
/// often took 1.4-3 s, and a reply expired after the 250 ms meant for
/// relayed uplink controls (re-sent every 250 ms). Nothing re-sends a
/// reply: it lives as long as the RRLS waits for it (REFRESH_REPLY_MS).
#[test]
fn a_host_control_reply_waits_out_a_busy_lane_for_the_rrls_reply_window() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    assert!(mesh.queue_command_proxy(&host_control_payload(1), 0));
    let reply = mesh
        .begin_transmission(1_000)
        .expect("reply still owed after 1 s");
    assert_eq!(
        reply.frame().bytes,
        encode(HOST_CONTROL, &host_control_payload(1))
    );
    mesh.finish_transmission(reply, true);
    assert!(mesh.queue_command_proxy(&host_control_payload(2), 2_000));
    assert!(
        mesh.begin_transmission(3_501).is_none(),
        "the RRLS has re-asked by now"
    );
    assert_eq!(mesh.bytes, 0);
}
/// An expired reply still queued must not refuse the next one: the worker
/// writes one at a time and only once no HOST_CONTROL is queued.
#[test]
fn an_expired_host_control_does_not_block_the_next() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    assert!(mesh.queue_command_proxy(&host_control_payload(1), 0));
    assert!(!mesh.queue_command_proxy(&host_control_payload(2), 1_500));
    assert!(mesh.queue_command_proxy(&host_control_payload(2), 1_501));
    let reply = mesh.begin_transmission(1_501).unwrap();
    assert_eq!(
        reply.frame().bytes,
        encode(HOST_CONTROL, &host_control_payload(2))
    );
    mesh.finish_transmission(reply, true);
    assert_eq!(mesh.bytes, 0);
    assert!(mesh.queue.is_empty());
}
/// The owed settings turn (radio_io SETTINGS_TURN_MS) also carries a queued
/// HOST_CONTROL reply, after any framing offer or mode reply: the receipt
/// stream that starved those starved the RRLS's replies too.
#[test]
fn the_owed_settings_turn_carries_a_host_control_reply() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    assert!(mesh.begin_owed_settings_transmission(0).is_none());
    assert!(mesh.queue_command_proxy(&host_control_payload(1), 0));
    let reply = mesh
        .begin_owed_settings_transmission(900)
        .expect("owed turn takes the reply");
    assert_eq!(
        reply.frame().bytes,
        encode(HOST_CONTROL, &host_control_payload(1))
    );
    assert!(mesh.finish_transmission(reply, false).is_none());
    let retry = mesh
        .begin_owed_settings_transmission(1_000)
        .expect("refused write is kept");
    mesh.finish_transmission(retry, true);
    assert_eq!(mesh.bytes, 0);
    // Expired: dropped, not written.
    assert!(mesh.queue_command_proxy(&host_control_payload(2), 2_000));
    assert!(mesh.begin_owed_settings_transmission(3_501).is_none());
    assert!(mesh.queue.is_empty());
    assert_eq!(mesh.bytes, 0);
    // The RRLS's own lane is not the primary's owed turn.
    let mut rrls = Mesh::new(Role::Rrls, 2);
    assert!(rrls.queue_command_proxy(&host_control_payload(1), 0));
    assert!(rrls.begin_owed_settings_transmission(0).is_none());
}
#[test]
fn receipt_boundary_metadata_survives_downlink_wrapping_and_priority_cap() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = sedsnet::packet::Packet::new(
        sedsnet::config::DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        "RF",
        1,
        42u64.to_le_bytes().to_vec().into(),
    )
    .unwrap();
    let bytes = sedsnet::wire_format::pack_packet(&packet);
    let mut relay = Mesh::new(Role::Rrls, 2);
    relay.incoming(true, &health(1, 0, false), 0);
    while relay.pop(0).is_some() {}
    relay.incoming(false, &bytes, 1);
    assert_eq!(relay.queue.front().unwrap().priority, 254);
    let tx = relay.begin_transmission(1).unwrap();
    assert!(tx.closes_packet_batch());
    assert!(tx.is_receipt());
    assert_eq!(
        decode(&tx.frame().bytes).unwrap(),
        (DOWN_DATA, bytes.as_ref())
    );
}
#[test]
fn process_restart_uses_its_boot_clock_for_the_initial_loss_deadline() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_RELAY_BOOT_CLOCK_CHILD";
    const NAME: &str = "rrls::tests::host_control_and_restart::process_restart_uses_its_boot_clock_for_the_initial_loss_deadline";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-relay-boot-{}.clock", std::process::id()));
        std::fs::write(&clock, "80008").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(clock);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut mesh = Mesh::new(Role::Primary, 3);
    assert_eq!(mesh.now(), 80008);
    for now in [80008, 81008, 83007] {
        mesh.tick(now);
        assert!(
            !mesh.fallback,
            "fresh process has not yet observed three seconds without a direct link"
        );
        assert_eq!(
            mesh.topology_observation(now).direct_age_ms,
            None,
            "boot clock must never fabricate observed direct traffic"
        );
    }
    mesh.tick(83008);
    assert!(
        mesh.fallback,
        "the original three-second loss threshold remains exact"
    );
    // Restoration (a5ab02b): RESTORE_MS of continuous direct frames and at
    // least RELAY_MIN_DWELL_MS in relay, both measured on the boot clock.
    let restore_at = 83008 + RELAY_MIN_DWELL_MS;
    let mut now = 83009;
    while now < restore_at {
        mesh.direct(now);
        mesh.tick(now);
        assert!(mesh.fallback, "relay keeps its minimum dwell");
        now += 500;
    }
    mesh.direct(restore_at);
    mesh.tick(restore_at - 1);
    assert!(mesh.fallback);
    mesh.tick(restore_at);
    assert!(
        !mesh.fallback,
        "restoration is exact on the process boot clock"
    );
}
#[test]
fn delayed_ready_is_presence_without_extending_command_lease() {
    let mut mesh = Mesh::new(Role::Primary, 42);
    mesh.sequence = 20;
    mesh.fallback = true;
    let mut payload = 42u32.to_le_bytes().to_vec();
    payload.extend_from_slice(&1u32.to_le_bytes());
    assert!(
        mesh.incoming(true, &encode(READY, &payload), 10_000)
            .is_none()
    );
    let observed = mesh.topology_observation(10_000);
    assert_eq!(observed.peer_age_ms, Some(0));
    assert!(!observed.command_ready);
    assert!(!observed.relaying);
    mesh.incoming(true, &encode(DOWN_DATA, &[1, 2, 3]), 10_001);
    assert!(mesh.topology_observation(10_002).relaying);
    assert!(!mesh.topology_observation(10_002).command_ready);
    assert!(!mesh.topology_observation(13_001).relaying);
}
#[test]
fn raw_uart_service_launch_defaults_to_primary_and_preserves_explicit_roles() {
    for interface in ["serial", "custom_serial", "raspberry_pi_gpio_uart"] {
        let link = serde_json::from_value(serde_json::json!({
            "interface": interface, "port": "/dev/test-radio", "protocol": "raw_uart"
        }))
        .unwrap();
        assert_eq!(role_for_link(&link, None).unwrap(), Some(Role::Primary));
        assert_eq!(role_for_link(&link, Some("off")).unwrap(), None);
        assert_eq!(
            role_for_link(&link, Some("rrls")).unwrap(),
            Some(Role::Rrls)
        );
        assert_eq!(
            role_for_link(&link, Some("primary")).unwrap(),
            Some(Role::Primary)
        );
        assert!(role_for_link(&link, Some("invalid")).is_err());
    }
    for config in [
        serde_json::json!({"interface":"serial","port":"/dev/test-radio","protocol":"packet_framed"}),
        serde_json::json!({"interface":"i2c"}),
    ] {
        let link = serde_json::from_value(config).unwrap();
        assert_eq!(role_for_link(&link, None).unwrap(), None);
    }
}
#[test]
fn recovery_liveness_uses_the_shared_virtual_clock_when_configured() {
    crate::mode_suite!(Hitl);
    const CHILD: &str = "GS_RRLS_CLOCK_REGRESSION_CHILD";
    const NAME: &str = "rrls::tests::host_control_and_restart::recovery_liveness_uses_the_shared_virtual_clock_when_configured";
    if std::env::var_os(CHILD).is_some() {
        let path = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let mesh = Mesh::new(Role::Rrls, 1);
        assert_eq!(
            mesh.now(),
            1000,
            "RRLS is using wall time instead of virtual time"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(
            mesh.now(),
            1000,
            "a paused MCU must not expire RRLS liveness"
        );
        std::fs::write(&path, "2000").unwrap();
        assert_eq!(mesh.now(), 2000);
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            mesh.now(),
            2000,
            "truncate/write races must retain the last tick"
        );
        std::fs::write(&path, "5").unwrap();
        assert_eq!(
            mesh.now(),
            2000,
            "clock reversal cannot renew expired leases"
        );
        println!("RRLS_SHARED_CLOCK_PASS");
        return;
    }
    // Isolate main's OnceLock clock configuration from concurrent tests.
    struct ClockDirectory(std::path::PathBuf);
    impl Drop for ClockDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = ClockDirectory(
        std::env::temp_dir().join(format!("rrls-clock-{}-{stamp}", std::process::id())),
    );
    std::fs::create_dir(&directory.0).unwrap();
    let path = directory.0.join("clock.txt");
    std::fs::write(&path, "1000").unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("GS_SIM_CLOCK_FILE", path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("isolated RRLS clock check timed out");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("RRLS_SHARED_CLOCK_PASS"),
        "RRLS clock regression: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn background_mode_reservation_is_bounded_mode_only_and_keeps_critical_precedence() {
    let mut mesh = Mesh::new(Role::Primary, 7);
    mesh.authenticated_settings_peer(0);
    assert!(mesh.queue_settings(b"OM\x02not-worker-tagged", 0));
    assert!(
        mesh.begin_mode_reply_transmission(500).is_none(),
        "background cannot promote documents or magic alone"
    );
    // The existing250ms document expiry remains unchanged.
    assert!(mesh.begin_transmission(500).is_none());
    assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 500));
    mesh.tick(500);
    assert!(
        mesh.begin_mode_reply_transmission(800).is_none(),
        "pending HEALTH is protected"
    );
    let health = mesh.begin_transmission_at_priority(800, 255).unwrap();
    mesh.finish_transmission(health, true);
    let mode = mesh
        .begin_mode_reply_transmission(800)
        .expect("mode remains owned after old250ms limit");
    assert!(
        decode(&mode.frame().bytes)
            .unwrap()
            .1
            .starts_with(b"OM\x02")
    );
    mesh.finish_transmission(mode, false);
    assert!(
        mesh.begin_mode_reply_transmission(5501).is_none(),
        "bounded5s expiry matches retry cadence"
    );
    assert_eq!(mesh.bytes, 0);
    assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 6000));
    assert!(
        mesh.begin_mode_reply_transmission(5999).is_none(),
        "clock reset cannot preserve future mode ownership indefinitely"
    );
    assert_eq!(mesh.bytes, 0);
}
#[test]
fn display_mode_session_requires_fresh_accepted_health_not_settings_presence() {
    let mut rr = Mesh::new(Role::Rrls, 99);
    rr.authenticated_settings_peer(0);
    assert!(rr.settings_available(0));
    assert_eq!(rr.operating_mode_session(0), None);
    let health = |session: u32, seq: u32| {
        let mut body = session.to_le_bytes().to_vec();
        body.extend(seq.to_le_bytes());
        body.push(1);
        encode(HEALTH, &body)
    };
    rr.incoming(true, &health(7, 1), 100);
    assert_eq!(rr.operating_mode_session(100), Some(7));
    rr.incoming(true, &health(8, 1), 101);
    assert_eq!(
        rr.operating_mode_session(101),
        Some(7),
        "another session cannot replace a live primary"
    );
    rr.incoming(true, &health(7, 1), 1999);
    assert_eq!(
        rr.operating_mode_session(2100),
        None,
        "duplicate HEALTH cannot renew lease"
    );
    rr.incoming(true, &health(8, 1), 2100);
    assert_eq!(rr.operating_mode_session(2100), Some(8));
    assert_eq!(
        rr.operating_mode_session(0),
        None,
        "clock regression is not fresh"
    );
    assert_eq!(
        Mesh::new(Role::Primary, 11).operating_mode_session(0),
        Some(11)
    );
}
#[test]
fn operating_mode_demux_preserves_shared_bounded_settings_inbox() {
    let mut rr = Mesh::new(Role::Rrls, 99);
    let document = vec![1, 2, 3];
    let mode = b"OM\x02display".to_vec();
    rr.incoming(true, &encode(SETTINGS, &mode), 0);
    rr.incoming(true, &encode(SETTINGS, &document), 0);
    assert_eq!(rr.take_settings(), Some(document));
    assert_eq!(rr.take_settings(), None);
    assert_eq!(rr.take_operating_mode(), Some(mode));
    assert_eq!(rr.take_operating_mode(), None);
}
#[test]
fn settings_are_bounded_and_never_displace_other_radio_work() {
    let mut mesh = Mesh::new(Role::Primary, 7);
    assert!(!mesh.queue_settings(&[1], 0));
    mesh.authenticated_settings_peer(0);
    assert!(mesh.queue_settings(&[1, 2, 3], 0));
    assert!(!mesh.queue_settings(&[4], 0));
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(POSITION, &[0; 39]),
        },
        255,
        0,
    );
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(UP_COMMAND, &[7]),
        },
        254,
        0,
    );
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(VOICE, &[8]),
        },
        1,
        0,
    );
    for expected in [POSITION, UP_COMMAND, VOICE, SETTINGS] {
        assert_eq!(decode(&mesh.pop(1).unwrap().bytes).unwrap().0, expected);
    }
    assert!(!mesh.queue_settings(&vec![0; paired_settings::auth::MAX_WIRE + 1], 1));
    assert!(!mesh.queue_settings(&[1], SETTINGS_PEER_AGE_MS));
    assert!(!mesh.voice_available(1));
    assert!(!mesh.active(1));
}
#[test]
fn unverified_settings_cannot_refresh_presence_forward_or_grow_an_unbounded_inbox() {
    let mut mesh = Mesh::new(Role::Primary, 7);
    for byte in 0..12 {
        assert!(mesh.incoming(true, &encode(SETTINGS, &[byte]), 0).is_none());
    }
    assert!(!mesh.settings_available(0));
    assert!(!mesh.active(0));
    assert!(mesh.pop(0).is_none());
    let frames: Vec<_> = std::iter::from_fn(|| mesh.take_settings()).collect();
    assert_eq!(frames, vec![vec![0], vec![1], vec![2], vec![3]]);
    assert_eq!(mesh.dropped, 8);
    let before = mesh.dropped;
    assert!(
        mesh.incoming(
            true,
            &encode(SETTINGS, &vec![0; paired_settings::auth::MAX_WIRE + 1]),
            0
        )
        .is_none()
    );
    assert!(mesh.take_settings().is_none());
    assert_eq!(mesh.dropped, before + 1);
}
#[test]
fn settings_expire_without_enabling_relay_or_local_recovery_commands() {
    let mut mesh = Mesh::new(Role::Rrls, 7);
    mesh.health_received = Some(0);
    assert!(mesh.queue_settings(&[9], 0));
    assert!(mesh.pop(251).is_none());
    assert!(mesh.local_tx(true, &[1], 251).is_none());
    assert!(!mesh.active(251));
}
/// HEALTH from a primary that has a fresh discovery route to the AV bay.
pub(super) fn health(session: u32, seq: u32, direct: bool) -> Vec<u8> {
    health_route(session, seq, direct, true)
}
pub(super) fn health_route(session: u32, seq: u32, direct: bool, av_bay_routed: bool) -> Vec<u8> {
    let mut p = session.to_le_bytes().to_vec();
    p.extend_from_slice(&seq.to_le_bytes());
    p.push(
        u8::from(direct)
            | if av_bay_routed {
                HEALTH_AV_BAY_ROUTED
            } else {
                0
            },
    );
    encode(HEALTH, &p)
}
/// An RRLS in takeover, the primary then cut for longer than the 30 s
/// discovery route lifetime and heard again from `now`.
pub(super) fn rrls_in_takeover_after_a_long_cut() -> (Mesh, u64, u32) {
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.assume_av_bay_heard_for_test();
    rr.incoming(true, &health(7, 1, true), 0);
    rr.tick(1);
    rr.tick(TAKEOVER_MS);
    assert!(rr.takeover());
    (rr, TAKEOVER_MS + 40_000, 2)
}
/// fullnet C-fix: the RRLS handed back 5.4 s after a 45 s cut ended, when
/// the primary heard it again but had not yet rediscovered the AV bay, and
/// the primary's Abort pressed then was "NOT sent to the AV bay: no fresh
/// discovery route" (re-sent 0.6 s and 1.6 s later; every board Aborted at
/// 4.5 s). The RRLS keeps authority until the primary's HEALTH reports a
/// fresh AV-bay route, the condition that Abort is sent under.
#[test]
fn the_rrls_hands_back_only_once_the_primary_has_a_fresh_av_bay_route() {
    let (mut rr, mut now, mut seq) = rrls_in_takeover_after_a_long_cut();
    let heard = now;
    while now < heard + RESTORE_MS + 5_000 {
        rr.incoming(true, &health_route(7, seq, true, false), now);
        rr.tick(now);
        seq += 1;
        now += 500;
    }
    assert!(
        rr.takeover(),
        "the primary is heard but cannot reach the AV bay yet"
    );
    rr.incoming(true, &health_route(7, seq, true, true), now);
    rr.tick(now);
    assert!(
        !rr.takeover(),
        "the primary has a fresh AV-bay route: authority back"
    );
}
/// Neither station can reach the AV bay: the RRLS holds no advantage, so
/// authority returns to the heard primary after the route lifetime.
#[test]
fn a_primary_that_never_reports_an_av_bay_route_gets_authority_back_after_the_route_lifetime() {
    let (mut rr, mut now, mut seq) = rrls_in_takeover_after_a_long_cut();
    rr.set_av_bay_routed(false);
    let heard = now;
    while now < heard + RESTORE_MS + HANDBACK_ROUTE_WAIT_MS - 500 {
        rr.incoming(true, &health_route(7, seq, true, false), now);
        rr.tick(now);
        seq += 1;
        now += 500;
        if now < heard + RESTORE_MS + HANDBACK_ROUTE_WAIT_MS - 500 {
            assert!(rr.takeover());
        }
    }
    rr.incoming(true, &health_route(7, seq, true, false), now + 1_000);
    rr.tick(now + 1_000);
    assert!(
        !rr.takeover(),
        "bounded: an older primary or one the AV bay never answers"
    );
}
/// The RRLS still reaches the AV bay and the primary does not: handing
/// control over would leave nobody able to command the AV bay, so the
/// RRLS keeps it, past the route lifetime, and says why.
#[test]
fn an_rrls_that_reaches_the_av_bay_keeps_command_until_the_primary_does() {
    let (mut rr, mut now, mut seq) = rrls_in_takeover_after_a_long_cut();
    rr.set_av_bay_routed(true);
    let heard = now;
    while now < heard + RESTORE_MS + HANDBACK_ROUTE_WAIT_MS + 10_000 {
        rr.incoming(true, &health_route(7, seq, true, false), now);
        rr.tick(now);
        seq += 1;
        now += 500;
    }
    assert!(rr.takeover(), "the primary still has no AV-bay route");
    assert!(
        rr.handback_waiting(),
        "the RRLS shows that it keeps command for that reason"
    );
    rr.incoming(true, &health_route(7, seq, true, true), now);
    rr.tick(now);
    assert!(!rr.takeover());
    assert!(!rr.handback_waiting());
}
