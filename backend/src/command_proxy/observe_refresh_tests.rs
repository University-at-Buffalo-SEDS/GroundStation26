use super::*;
#[test]
fn refresh_is_bounded_and_only_when_idle_on_a_direct_link() {
    let p = OBSERVE_REFRESH_MS;
    assert!(observe_refresh_due(0, None, true, true, p));
    assert!(!observe_refresh_due(0, None, false, true, p));
    assert!(!observe_refresh_due(0, None, true, false, p));
    assert!(!observe_refresh_due(
        OBSERVE_REFRESH_MS - 1,
        Some(0),
        true,
        true,
        p
    ));
    assert!(observe_refresh_due(
        OBSERVE_REFRESH_MS,
        Some(0),
        true,
        true,
        p
    ));
    // A clock that moved backwards restarts the period instead of stalling.
    assert!(observe_refresh_due(5, Some(10), true, true, p));
    // Worst case: no reply is ever heard, so one copy at most every
    // REFRESH_REPLY_MS + 200 ms (retries, then the shortened period),
    // each answered by a full reply. Counting both as MAX_WIRE frames with
    // mesh framing (actual: 132 B query, 238 B reply, about 240 B/s), it
    // stays under a tenth of the shipped profile's 30 kbit/s usable air.
    // An RRLS that hears replies sends one query per 10 s.
    let worst_bytes_per_s = 2 * (MAX_WIRE as u64 + 16) * 1000 / (REFRESH_REPLY_MS + 200);
    assert!(
        worst_bytes_per_s <= 30_000 / 8 / 10,
        "{worst_bytes_per_s} B/s"
    );
}
/// Bench 2026-11-11 (rrls-txgap-ROOTCAUSE.md): the idle refresh was one
/// unacknowledged frame every 10 s, and 79% of them were lost on the
/// shared air, so the primary showed the RRLS Offline for most of the run.
#[test]
fn an_unanswered_refresh_is_retried_with_jitter_then_the_period_shortens() {
    // Retries: copies 1..=3 may be followed by another, after its delay.
    let delay = refresh_retry_delay();
    assert!((REFRESH_REPLY_MS + 200..=REFRESH_REPLY_MS + 700).contains(&delay));
    assert!(!refresh_retry_due(
        1_000 + delay - 1,
        1,
        Some((1_000, delay)),
        true,
        true
    ));
    assert!(refresh_retry_due(
        1_000 + delay,
        1,
        Some((1_000, delay)),
        true,
        true
    ));
    assert!(refresh_retry_due(
        1_000 + delay,
        3,
        Some((1_000, delay)),
        true,
        true
    ));
    assert!(
        !refresh_retry_due(1_000 + delay, 4, Some((1_000, delay)), true, true),
        "three retries"
    );
    assert!(
        !refresh_retry_due(1_000 + delay, 0, Some((1_000, delay)), true, true),
        "answered"
    );
    assert!(
        !refresh_retry_due(1_000 + delay, 1, Some((1_000, delay)), false, true),
        "relaying"
    );
    assert!(
        !refresh_retry_due(1_000 + delay, 1, Some((1_000, delay)), true, false),
        "busy"
    );
    // Period: 10 s while an exchange was verified in the last 10 s, else 5 s.
    assert_eq!(
        observe_refresh_period(20_000, Some(15_000)),
        OBSERVE_REFRESH_MS
    );
    assert_eq!(
        observe_refresh_period(20_000, Some(10_000)),
        REFRESH_STALE_PERIOD_MS
    );
    assert_eq!(
        observe_refresh_period(20_000, None),
        REFRESH_STALE_PERIOD_MS
    );
    assert_eq!(
        observe_refresh_period(20_000, Some(30_000)),
        REFRESH_STALE_PERIOD_MS
    );
    // With the reply window, a stale RRLS still sends within the primary's
    // 15 s Offline threshold several times over.
    assert!(REFRESH_STALE_PERIOD_MS + REFRESH_REPLY_MS + 700 < 15_000 / 2);
}
#[test]
fn discovery_is_spread_and_never_silent_for_long() {
    let mut previous = 0;
    for step in 0..20u8 {
        let base = DISCOVERY_STEPS_MS[usize::from(step).min(4)];
        for _ in 0..50 {
            let delay = discovery_delay(step);
            assert!(
                delay >= base * 7 / 10 && delay <= base * 13 / 10,
                "step {step}: {delay}"
            );
            assert!(delay <= 8_000 * 13 / 10, "never silent past 8 s + 30%");
        }
        assert!(base >= previous, "backs off");
        previous = base;
    }
    // The first five steps spread over about 15 s, not one second.
    assert_eq!(DISCOVERY_STEPS_MS.iter().sum::<u64>(), 15_500);
    // Spread, not fixed: one of 200 delays differs from the base.
    assert!((0..200).any(|_| discovery_delay(2) != 2_000));
}
#[test]
fn request_copies_wait_a_turn_and_stay_inside_the_freshness_window() {
    for id in [[0u8; 16], [255; 16], [150; 16], [7; 16]] {
        for attempts in 0..REQUEST_COPIES {
            let delay = request_resend_delay(&id, attempts);
            assert!((REQUEST_RESEND_MS..=REQUEST_RESEND_MS + 150).contains(&delay));
        }
    }
    // All copies fit in the 4-period window (HEALTH every 500 ms).
    assert!(u64::from(REQUEST_COPIES - 1) * REQUEST_RESEND_MS <= u64::from(SEQUENCE_WINDOW) * 500);
}
