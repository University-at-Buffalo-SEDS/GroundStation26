//! Statistics reads against the simulated modem. No serial device.
use super::super::super::radio_link_stats::{ReadOutcome, parse_ati7};
use super::*;
use std::cell::Cell;

/// Passes through to the modem and raises `flag` when the host sends
/// `trigger` (a whole command line, or `+++`).
struct Spy<'a> {
    modem: &'a mut SimModem,
    trigger: &'static [u8],
    sent: Vec<u8>,
    flag: &'a Cell<Option<Duration>>,
}

impl ModemIo for Spy<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.modem.write(bytes)?;
        self.sent.extend_from_slice(&bytes[..n]);
        if self.flag.get().is_none()
            && self
                .sent
                .windows(self.trigger.len())
                .any(|w| w == self.trigger)
        {
            self.flag.set(Some(self.modem.now));
        }
        Ok(n)
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.modem.read(buf)
    }
    fn now(&self) -> Duration {
        self.modem.now
    }
    fn sleep(&mut self, duration: Duration) {
        self.modem.sleep(duration)
    }
}

fn never() -> bool {
    false
}

#[test]
fn ati7_is_read_and_the_modem_returns_to_data_mode_untouched() {
    let mut modem = SimModem::new();
    let read = read_stats(&mut modem, STATS_TIMING, &never);
    assert_eq!(read.outcome, ReadOutcome::Read, "{}", read.summary);
    assert_eq!(read.data_mode, "resumed");
    assert_eq!(read.identity.as_deref(), Some("RFD ASYNC 4.03 on RFD900X2"));
    let counters = parse_ati7(&read.raw).unwrap();
    assert_eq!(counters.local_rssi, Some(182));
    assert_eq!(counters.rx_errors, Some(4));
    assert_eq!(modem.state, State::Data);
    assert_eq!(modem.eeprom_writes, 0);
    // Nothing reached the air: every byte went to command mode.
    assert_eq!(modem.air_bytes, 0);
    // Guard 1.1 s, +++ answer about 1.2 s, three short commands.
    assert!(read.duration_ms < 4_000, "{}", read.duration_ms);
}

#[test]
fn an_error_or_unknown_ati7_answer_is_kept_raw_and_unparsed() {
    let mut modem = SimModem::new();
    modem.ati7 = None;
    let read = read_stats(&mut modem, STATS_TIMING, &never);
    assert_eq!(read.outcome, ReadOutcome::Unparsed);
    assert_eq!(read.data_mode, "resumed");
    assert_eq!(modem.state, State::Data);

    let mut modem = SimModem::new();
    modem.ati7 = Some("no report in this build".into());
    let read = read_stats(&mut modem, STATS_TIMING, &never);
    assert_eq!(read.outcome, ReadOutcome::Unparsed);
    assert_eq!(read.raw, vec!["no report in this build".to_string()]);
}

#[test]
fn a_silent_modem_is_no_response_and_bounded() {
    let mut modem = SimModem::new();
    modem.dead = true;
    let read = read_stats(&mut modem, STATS_TIMING, &never);
    assert_eq!(read.outcome, ReadOutcome::NoResponse);
    assert!(read.duration_ms <= STATS_TIMING.overall.as_millis() as u64 + 7_000);
}

#[test]
fn cancel_before_plus_sends_nothing() {
    let mut modem = SimModem::new();
    let cancelled = || true;
    let read = read_stats(&mut modem, STATS_TIMING, &cancelled);
    assert_eq!(read.outcome, ReadOutcome::Cancelled);
    assert_eq!(read.data_mode, "untouched");
    assert_eq!(modem.written, 0, "no byte may reach the modem");
}

#[test]
fn cancel_during_the_guard_sends_nothing_and_returns_within_a_poll() {
    let mut modem = SimModem::new();
    let start = modem.now;
    let polls = Cell::new(0u32);
    // The first polls pass (gate checks); then the Abort arrives mid-guard.
    let cancel = || {
        polls.set(polls.get() + 1);
        polls.get() > 5
    };
    let read = read_stats(&mut modem, STATS_TIMING, &cancel);
    assert_eq!(read.outcome, ReadOutcome::Cancelled);
    assert_eq!(modem.written, 0);
    assert!(modem.now - start < Duration::from_millis(1_100));
}

#[test]
fn an_abort_in_command_mode_gives_the_radio_back_at_once() {
    for trigger in [&b"ATI7\r"[..], b"ATI\r", b"+++"] {
        let mut modem = SimModem::new();
        let flag = Cell::new(None);
        let mut spy = Spy {
            modem: &mut modem,
            trigger,
            sent: Vec::new(),
            flag: &flag,
        };
        let cancel = || flag.get().is_some();
        let read = read_stats(&mut spy, STATS_TIMING, &cancel);
        let at = flag.get().expect("trigger sent");
        let released = spy.modem.now;
        assert_eq!(read.outcome, ReadOutcome::Cancelled, "{trigger:?}");
        // From the Abort to the port being free: one poll, CR, ATO and its
        // 150 ms wait.
        assert!(
            released - at < Duration::from_millis(400),
            "{trigger:?}: {:?}",
            released - at
        );
        let modem = spy.modem;
        // +++ not yet accepted: the CR breaks it (the modem never enters
        // command mode). Otherwise ATO returns it to data mode.
        assert_eq!(modem.state, State::Data, "{trigger:?}");
        if trigger != b"+++" {
            assert_eq!(read.data_mode, "resumed");
        }
        assert_eq!(modem.eeprom_writes, 0);
    }
}

#[test]
fn ato_refused_falls_back_to_a_reboot_into_data_mode() {
    let mut modem = SimModem::new();
    modem.ato_error = true;
    let read = read_stats(&mut modem, STATS_TIMING, &never);
    assert_eq!(read.outcome, ReadOutcome::Read);
    assert_eq!(read.data_mode, "rebooted");
    modem.sleep(Duration::from_secs(2));
    assert_eq!(modem.state, State::Data);
    assert_eq!(modem.eeprom_writes, 0);
}

/// Calls `on_trigger` once, on the read's own thread, as the host sends
/// `trigger`: the modem is in command mode and the read holds the port.
struct AbortMidRead<'a> {
    modem: &'a mut SimModem,
    trigger: &'static [u8],
    sent: Vec<u8>,
    at: Option<Duration>,
    on_trigger: &'a dyn Fn(),
}

impl ModemIo for AbortMidRead<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.modem.write(bytes)?;
        self.sent.extend_from_slice(&bytes[..n]);
        if self.at.is_none()
            && self
                .sent
                .windows(self.trigger.len())
                .any(|w| w == self.trigger)
        {
            self.at = Some(self.modem.now);
            (self.on_trigger)();
        }
        Ok(n)
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.modem.read(buf)
    }
    fn now(&self) -> Duration {
        self.modem.now
    }
    fn sleep(&mut self, duration: Duration) {
        self.modem.sleep(duration)
    }
}

/// An operator Abort pressed while `ATI7` is in flight (modem in command
/// mode, port held by the read). The production request and publisher run;
/// the read's cancel is the production one (the Abort epoch). The ABORT is
/// handed to the router side while the read still holds the port (the read
/// thread is parked until it is), so the Abort never waits for the read; the
/// read then gives the radio back within one poll, `ATO` and its wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_abort_during_ati7_is_published_and_the_port_freed_at_once() {
    use crate::comms::radio_link_stats::abort_epoch;
    use sedsnet::router::{Router, RouterConfig, RouterSideOptions};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    crate::telemetry_schema::initialize().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(RouterConfig::new([]).with_sender("GS")));
    let aborts = Arc::new(Mutex::new(0u32));
    let seen = aborts.clone();
    let side = router.add_side_packed_with_options(
        "rocket_comms",
        move |bytes| {
            if let Ok(packet) = sedsnet::wire_format::unpack_packet(bytes)
                && packet.data_type() == crate::telemetry_schema::data_type("ABORT")
                && packet.payload().starts_with(b"SEDS_MANUAL_ABORT_V1:")
            {
                *seen.lock().unwrap() += 1;
            }
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: false,
            ..Default::default()
        },
    );
    let announce = sedsnet::discovery::build_discovery_announce(
        "WIRE",
        123,
        &[crate::telemetry_schema::endpoint("ABORT")],
    )
    .unwrap();
    router
        .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    crate::manual_abort_publisher::spawn(state.clone(), router.clone()).unwrap();

    // Abort requests from other tests running in parallel also move the
    // epoch; a read cancelled before ATI7 by one of them is run again.
    for _ in 0..20 {
        let epoch = abort_epoch();
        let (state, router, aborts) = (state.clone(), router.clone(), aborts.clone());
        let read = std::thread::spawn(move || {
            let mut modem = SimModem::new();
            let request_took = Mutex::new(None);
            let published_within = Mutex::new(None);
            let abort = || {
                let started = Instant::now();
                let before = *aborts.lock().unwrap();
                state.manual_abort_intent.request();
                *request_took.lock().unwrap() = Some(started.elapsed());
                // Held here: the read cannot continue (or release the port)
                // until the Abort is out.
                let deadline = started + Duration::from_secs(30);
                while *aborts.lock().unwrap() == before && Instant::now() < deadline {
                    let _ = router.process_all_queues_with_timeout(0);
                    std::thread::sleep(Duration::from_millis(1));
                }
                if *aborts.lock().unwrap() > before {
                    *published_within.lock().unwrap() = Some(started.elapsed());
                }
            };
            let mut io = AbortMidRead {
                modem: &mut modem,
                trigger: b"ATI7\r",
                sent: Vec::new(),
                at: None,
                on_trigger: &abort,
            };
            let cancel = move || abort_epoch() != epoch;
            let read = read_stats(&mut io, STATS_TIMING, &cancel);
            let at = io.at;
            let released = io.modem.now;
            let request_took = *request_took.lock().unwrap();
            let published_within = *published_within.lock().unwrap();
            (
                read,
                at,
                released,
                request_took,
                published_within,
                modem.state,
            )
        });
        let (read, at, released, request_took, published_within, modem_state) =
            read.join().unwrap();
        let Some(at) = at else {
            // Cancelled before ATI7 by another test's Abort.
            assert_eq!(read.outcome, ReadOutcome::Cancelled);
            continue;
        };
        // The request is a few atomics and a short lock: never the read.
        let request_took = request_took.expect("the Abort request returned");
        assert!(
            request_took < Duration::from_secs(5),
            "request took {request_took:?}"
        );
        published_within.expect("the ABORT was published while the read held the port");
        assert_eq!(read.outcome, ReadOutcome::Cancelled, "{}", read.summary);
        assert!(
            released - at < Duration::from_millis(400),
            "port held {:?} after the Abort",
            released - at
        );
        assert_eq!(read.data_mode, "resumed");
        assert_eq!(modem_state, State::Data);
        return;
    }
    panic!("every attempt was cancelled before ATI7 by other tests' Aborts");
}
