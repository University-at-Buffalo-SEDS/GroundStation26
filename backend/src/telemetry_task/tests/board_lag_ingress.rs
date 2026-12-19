//! The load-cell capture and auto-tare receipt (`packet::live_receipt`)
//! takes a board's learned steady clock lag out, through the same
//! `network_stamp::board_lag` table as every receive path. Synthetic data only.

use super::*;

/// Network time now and its epoch, as the receipt reads it.
fn network_now() -> (i64, u16) {
    network_time_router()
        .and_then(|router| router.network_time_ms_with_epoch())
        .map(|(ms, epoch)| (ms as i64, epoch))
        .unwrap_or_else(|| (get_current_timestamp_ms() as i64, 0))
}

fn kg1000_behind(behind_ms: i64) -> Packet {
    let (now, epoch) = network_now();
    Packet::new(
        crate::telemetry_schema::data_type("KG1000"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        u64::try_from(now - behind_ms).unwrap(),
        f32_payload(&[0.25]),
    )
    .expect("KG1000 packet")
    .with_time_epoch(epoch)
}

/// Whether a capture `behind_ms` old by its stamp counts toward auto-tare.
fn tare_fresh(behind_ms: i64) -> bool {
    let pkt = kg1000_behind(behind_ms);
    let receipt = live_receipt(&pkt, get_current_timestamp_ms() as i64);
    tare_source_fresh(&pkt, receipt.network_ms)
}

#[test]
fn the_capture_and_auto_tare_receipt_applies_a_steady_board_lag() {
    let lags = crate::network_stamp::board_lag::isolate_for_test(0);
    // DAQ clock 2.5 s behind network time, 50 Hz for 12 s of the table's clock.
    for now in (0..12_000).step_by(20) {
        lags.set_now_ms(now);
        let fresh = tare_fresh(2_500);
        if now < 10_000 {
            assert!(!fresh, "not learned yet at {now} ms: 2.5 s reads as stale");
        } else {
            assert!(fresh, "learned at {now} ms: the steady lag is taken out");
        }
    }
    // The stream stops for 1.5 s: the next capture is judged by its full age.
    lags.set_now_ms(13_500);
    assert!(!tare_fresh(2_500), "a stream that stops is relearned");
}

#[test]
fn the_capture_receipt_does_not_forgive_a_growing_queue() {
    let lags = crate::network_stamp::board_lag::isolate_for_test(0);
    // Captures queue up 100 ms more each second (1.0 s to 3.0 s over 20 s).
    for now in (0..20_000).step_by(20) {
        lags.set_now_ms(now);
        let behind = 1_000 + i64::try_from(now / 10).unwrap();
        if behind > 2_000 {
            assert!(!tare_fresh(behind), "{behind} ms of queue at {now} ms");
        } else {
            tare_fresh(behind);
        }
    }
}
