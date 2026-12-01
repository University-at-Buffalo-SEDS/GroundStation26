use super::*;

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// `tdm_show_rssi` in ArduPilot/SiK Firmware/radio/tdm.c, without and with
/// AES (`crce`).
const SIK: &str =
    "L/R RSSI: 182/176  L/R noise: 41/39 pkts: 37  txe=0 rxe=4 stx=0 srx=2 ecc=5/3 temp=38 dco=0";
const SIK_AES: &str = "L/R RSSI: 120/0  L/R noise: 30/0 pkts: 12  txe=1 rxe=0 stx=0 srx=0 ecc=0/0 crce=7 temp=-3 dco=4";

#[test]
fn sik_report_is_parsed() {
    let c = parse_ati7(&lines(SIK)).unwrap();
    assert_eq!((c.local_rssi, c.remote_rssi), (Some(182), Some(176)));
    assert_eq!((c.local_noise, c.remote_noise), (Some(41), Some(39)));
    assert_eq!(c.packets_since_report, Some(37));
    assert_eq!((c.tx_errors, c.rx_errors), (Some(0), Some(4)));
    assert_eq!(
        (c.serial_tx_overflow, c.serial_rx_overflow),
        (Some(0), Some(2))
    );
    assert_eq!(
        (c.corrected_errors, c.corrected_packets),
        (Some(5), Some(3))
    );
    assert_eq!((c.temperature_c, c.duty_cycle_offset), (Some(38), Some(0)));
    assert!(c.other.is_empty());
    let c = parse_ati7(&lines(SIK_AES)).unwrap();
    assert_eq!(c.crc_errors, Some(7));
    assert_eq!(c.temperature_c, Some(-3));
    // A report split over two lines (two printf calls) parses the same.
    let split = lines(
        "L/R RSSI: 182/176  L/R noise: 41/39 pkts: 37\ntxe=0 rxe=4 stx=0 srx=2 ecc=5/3 temp=38 dco=0",
    );
    assert_eq!(parse_ati7(&split), parse_ati7(&lines(SIK)));
}

#[test]
fn unknown_formats_keep_what_they_can_and_garbage_is_none() {
    let c = parse_ati7(&lines("RSSI: 150 noise: 60 lost=3 Bad=x")).unwrap();
    assert_eq!((c.local_rssi, c.local_noise), (Some(150), Some(60)));
    assert_eq!(c.other.get("lost"), Some(&3));
    assert!(!c.other.contains_key("bad"));
    assert!(parse_ati7(&lines("ERROR")).is_none());
    assert!(parse_ati7(&[]).is_none());
    assert!(parse_ati7(&lines("\u{7f}#% Z9q")).is_none());
}

#[test]
fn signal_margin_and_sik_scale() {
    let c = parse_ati7(&lines(SIK)).unwrap();
    let s = signal(&c);
    assert_eq!(s.margin, Some(141));
    assert_eq!(s.remote_margin, Some(137));
    assert_eq!(s.margin_db_sik_scale, Some(74.2));
    // 182 / 1.9 - 127 = -31.2
    assert_eq!(s.rssi_dbm_sik_scale, Some(-31.2));
    assert_eq!(signal(&ModemCounters::default()), Signal::default());
}

#[test]
fn modem_deltas_and_reboot_detection() {
    let then = parse_ati7(&lines(SIK)).unwrap();
    let mut now = then.clone();
    now.packets_since_report = Some(96);
    now.rx_errors = Some(8);
    now.corrected_packets = Some(3);
    let d = modem_delta(&then, &now, 60_000);
    assert!(!d.counters_reset);
    assert_eq!(
        (d.packets, d.rx_errors, d.corrected_packets),
        (Some(96), Some(4), Some(0))
    );
    assert_eq!(d.damaged_percent, Some(4.0));
    assert_eq!(d.corrected_percent, Some(0.0));
    // The modem rebooted: cumulative counters restart.
    now.rx_errors = Some(1);
    let d = modem_delta(&then, &now, 60_000);
    assert!(d.counters_reset);
    assert_eq!(d.rx_errors, Some(1));
}

#[test]
fn host_deltas_and_percentages() {
    let then = HostTotals {
        good_frames: 100,
        crc_failures: 1,
        radio_rx_packets: Some(500),
        radio_tx_packets: Some(200),
        radio_tx_retries: Some(10),
    };
    let now = HostTotals {
        good_frames: 196,
        crc_failures: 5,
        radio_rx_packets: Some(800),
        radio_tx_packets: Some(300),
        radio_tx_retries: Some(15),
    };
    let d = host_delta(&then, &now, 10_000);
    assert_eq!((d.good_frames, d.crc_failures), (96, 4));
    assert_eq!(d.crc_failure_percent, Some(4.0));
    assert_eq!(d.radio_rx_packets, Some(300));
    assert_eq!(d.retry_percent, Some(5.0));
    let none = host_delta(&HostTotals::default(), &HostTotals::default(), 0);
    assert_eq!(none.crc_failure_percent, None);
    assert_eq!(none.radio_tx_packets, None);
}

#[test]
fn damaged_vs_lost_combines_air_and_host() {
    let modem = ModemDelta {
        packets: Some(90),
        rx_errors: Some(6),
        corrected_packets: Some(0),
        corrected_percent: Some(0.0),
        ..Default::default()
    };
    let host = HostDelta {
        good_frames: 100,
        crc_failures: 4,
        radio_tx_retries: Some(7),
        ..Default::default()
    };
    let v = damaged_vs_lost(&modem, Some(&host));
    assert_eq!(v.air_damaged_dropped, Some(6));
    assert_eq!(v.host_damaged, 4);
    assert_eq!(v.reliable_retries, Some(7));
    // (6 + 4) / (90 + 6 + 100 + 4) = 5 %
    assert_eq!(v.damaged_percent, Some(5.0));
}

#[test]
fn host_intervals_and_sums() {
    let mut store = Store::default();
    let mut record = |t: u64, good: u64| {
        let totals = HostTotals {
            good_frames: good,
            ..Default::default()
        };
        let previous = store.last_host.replace((t, totals));
        previous.map(|(then_ms, then)| HostInterval {
            end_unix_ms: t,
            delta: host_delta(&then, &totals, t - then_ms),
            modem_hold: false,
        })
    };
    assert!(record(0, 0).is_none());
    let a = record(10_000, 50).unwrap();
    let b = record(20_000, 150).unwrap();
    let sum = sum_host(&[a, b]).unwrap();
    assert_eq!((sum.span_ms, sum.good_frames), (20_000, 150));
    assert!(sum_host(&[]).is_none());
}

#[test]
fn poll_is_opt_in_and_never_faster_than_a_minute() {
    assert_eq!(parse_poll(None), None);
    assert_eq!(parse_poll(Some("0")), None);
    assert_eq!(parse_poll(Some("junk")), None);
    assert_eq!(parse_poll(Some("5")), Some(MIN_POLL_S));
    assert_eq!(parse_poll(Some(" 300 ")), Some(300));
    assert!(!poll_due(None, None, 1_000_000));
    assert!(poll_due(Some(60), None, 0));
    assert!(!poll_due(Some(60), Some(1_000), 60_999));
    assert!(poll_due(Some(60), Some(1_000), 61_000));
}

#[test]
fn statistics_are_read_only_in_startup_or_idle() {
    use crate::types::FlightState as F;
    assert!(flight_state_block(F::Startup).is_none());
    assert!(flight_state_block(F::Idle).is_none());
    for state in [
        F::PreFill,
        F::FillTest,
        F::Armed,
        F::Launch,
        F::Aborted,
        F::Landed,
    ] {
        assert!(flight_state_block(state).is_some(), "{state:?}");
    }
}

#[test]
fn abort_requests_bump_the_epoch() {
    let before = abort_epoch();
    note_abort_requested();
    assert!(abort_epoch() > before);
}

#[test]
fn recorded_rows_carry_the_documented_types() {
    let interval = HostInterval {
        end_unix_ms: 42,
        delta: HostDelta::default(),
        modem_hold: true,
    };
    match host_row(&interval) {
        crate::telemetry_db::DbWrite::Telemetry {
            data_type,
            timestamp_ms,
            payload_json,
            ..
        } => {
            assert_eq!(data_type, HOST_DATA_TYPE);
            assert_eq!(timestamp_ms, 42);
            let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
            assert_eq!(v["modem_hold"], true);
            assert!(v.get("good_frames").is_some(), "flattened delta");
        }
        _ => panic!("telemetry row expected"),
    }
}

#[tokio::test]
async fn station_gate_blocks_outside_idle_and_on_any_abort() {
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    assert_eq!(block_reason(&state), None);
    *state.state.lock().unwrap() = crate::types::FlightState::PreFill;
    assert!(block_reason(&state).unwrap().contains("PreFill"));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let before = abort_epoch();
    state.manual_abort_intent.request();
    // The request itself cancels a running read, and the gate stays closed.
    assert!(abort_epoch() > before);
    assert!(block_reason(&state).unwrap().contains("Abort"));
}
