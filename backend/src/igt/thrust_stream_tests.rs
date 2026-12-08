use super::*;

fn vehicle() -> Vehicle {
    Vehicle {
        dry_kg: 40.0,
        prop_kg: 6.7,
        cda_m2: 0.0105,
        drogue_cda_m2: 1.2,
        main_cda_m2: 9.0,
    }
}

/// A measured-like burn: 0.3 s rise to 3.3 kN, decaying to burnout at 5 s.
fn burn_n(t: f64) -> f64 {
    if !(0.0..5.0).contains(&t) {
        0.0
    } else if t < 0.3 {
        3300.0 * t / 0.3
    } else {
        3300.0 - 330.0 * (t - 0.3)
    }
}

fn upload() -> Upload {
    Upload::new(0, vehicle(), 5.0, burn_n, "test").unwrap()
}

fn status(
    session: u8,
    state: u8,
    config: bool,
    pred_next: u16,
    live_next: u16,
) -> [u8; STATUS_BYTES] {
    let mut p = [0u8; STATUS_BYTES];
    p[0] = session;
    p[1] = state | if config { 1 << 3 } else { 0 };
    p[2..4].copy_from_slice(&live_next.to_le_bytes());
    p[4..6].copy_from_slice(&live_next.to_le_bytes());
    p[6..8].copy_from_slice(&pred_next.to_le_bytes());
    p[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
    p[10..12].copy_from_slice(&1234i16.to_le_bytes());
    p[12..14].copy_from_slice(&2u16.to_le_bytes());
    p
}

fn seqs(frame: &[u8; FRAME_BYTES]) -> (u8, u16, Option<u16>) {
    let a = u16::from_le_bytes([frame[2], frame[3]]);
    let b = u16::from_le_bytes([frame[4], frame[5]]);
    (frame[0], a, (frame[0] & HAS_B != 0).then_some(b))
}

#[test]
fn status_decodes_every_field() {
    let mut p = status(9, 3, true, 26, 41);
    p[1] |= (1 << 4) | (1 << 5);
    p[4..6].copy_from_slice(&44u16.to_le_bytes());
    p[8..10].copy_from_slice(&40u16.to_le_bytes());
    let s = decode_status(&p).unwrap();
    assert_eq!(s.session, 9);
    assert_eq!(s.state, FcState::Live);
    assert!(s.config && s.pred && s.ignited);
    assert_eq!(
        (
            s.live_next,
            s.live_high,
            s.pred_next,
            s.play_seq,
            s.thrust_n,
            s.patched
        ),
        (41, 44, 26, Some(40), 1234, 2)
    );
    assert!(decode_status(&p[..12]).is_none());
}

#[test]
fn upload_samples_the_curve_and_lays_out_the_config() {
    let u = upload();
    // 5 s at 20 ms: 251 samples, 26 batches
    assert_eq!(u.pred.len(), 26);
    assert_eq!(u.pred[0][0], 0);
    assert_eq!(u.pred[1][5], burn_n(0.3).round() as i16);
    assert!((u.peak_n - 3300.0).abs() < 1.0);
    assert_eq!(u.ignition_threshold_n(), 165.0);
    let c = u.config_frame();
    assert_eq!(c[0], KIND_CONFIG);
    assert_eq!(u16::from_le_bytes([c[2], c[3]]), 26);
    assert_eq!(u16::from_le_bytes([c[4], c[5]]), 2000);
    assert_eq!(u32::from_le_bytes(c[8..12].try_into().unwrap()), 8_100);
    assert_eq!(u32::from_le_bytes(c[12..16].try_into().unwrap()), 10_100);
    assert_eq!(f32::from_le_bytes(c[16..20].try_into().unwrap()), 40.0);
    assert_eq!(f32::from_le_bytes(c[36..40].try_into().unwrap()), 1.0);
    // a curve with nothing in it, or an impossible vehicle, is refused
    assert!(Upload::new(0, vehicle(), 5.0, |_| 0.0, "x").is_err());
    assert!(
        Upload::new(
            0,
            Vehicle {
                dry_kg: 0.0,
                ..vehicle()
            },
            5.0,
            burn_n,
            "x"
        )
        .is_err()
    );
}

#[test]
fn reference_upload_is_a_plausible_vehicle() {
    let u = upload_from_prediction(3, 890.0).unwrap();
    assert!(
        u.vehicle.dry_kg > 20.0 && u.vehicle.dry_kg < 80.0,
        "{:?}",
        u.vehicle
    );
    // 6 in body: Cd 0.3..0.8 on 0.019 m^2
    assert!(
        u.vehicle.cda_m2 > 0.004 && u.vehicle.cda_m2 < 0.02,
        "{:?}",
        u.vehicle
    );
    // drogue ~25 m/s, main ~7 m/s
    assert!(u.vehicle.drogue_cda_m2 > 0.5 && u.vehicle.main_cda_m2 > u.vehicle.drogue_cda_m2);
    assert!(u.pred.len() >= 25 && u.pred.len() <= PRED_MAX);
    assert!(u.peak_n > 1000.0);
}

#[test]
fn upload_sends_the_config_then_the_curve_until_the_fc_holds_it() {
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let now = 1_000_000;
    // no FC status: nothing
    assert!(rt.frames(now).is_empty());
    rt.observe_status(&status(0, 1, false, 0, 0), now);
    let f = rt.frames(now);
    assert_eq!(f.len(), 1);
    assert_eq!((f[0][0], f[0][1]), (KIND_CONFIG, session));
    // config held: the curve, two frames of two batches a turn
    rt.observe_status(&status(session, 1, true, 0, 0), now);
    let mut covered = std::collections::BTreeSet::new();
    // a 200 ms turn after the config frame; nothing in between
    assert!(rt.frames(now + 150).is_empty());
    for turn in 1..8 {
        let f = rt.frames(now + turn * 200);
        assert_eq!(f.len(), 2);
        for frame in &f {
            let (kind, a, b) = seqs(frame);
            assert_eq!(kind & 3, KIND_PRED);
            covered.insert(a);
            covered.extend(b);
        }
    }
    assert_eq!(covered.len(), 26);
    // the FC reports what it holds contiguously: the next frames start there
    rt.observe_status(&status(session, 1, true, 20, 0), now + 1600);
    let (_, a, _) = seqs(&rt.frames(now + 1600)[0]);
    assert!(a >= 20);
    // all of it: Ready, nothing more to send before Launch
    rt.observe_status(&status(session, 2, true, 26, 0), now + 1800);
    assert!(rt.frames(now + 1800).is_empty());
    // a stale status stops everything
    rt.observe_status(&status(session, 1, true, 0, 0), now + 1800);
    assert!(rt.frames(now + 1800 + STATUS_FRESH_MS + 1).is_empty());
}

/// Feed the load at 50 Hz (kg, on the station clock) from Launch.
fn feed(rt: &Runtime, launch: i64, until_ms: i64, baseline_kg: f64) {
    for t in (0..until_ms).step_by(20) {
        let burn_t = (t - PREDICTED_IGNITION_MS as i64) as f64 / 1000.0;
        rt.observe_load(launch + t + 7, baseline_kg + burn_n(burn_t) / G0);
    }
}

#[test]
fn live_stream_sends_the_newest_batch_with_the_previous_and_ends_after_burnout() {
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 30_000, 3.0);
    let mut sent = Vec::new();
    let mut acked = 0u16;
    let mut end = None;
    let mut t = launch;
    while t < launch + 30_000 {
        rt.observe_status(&status(session, 3, true, 26, acked), t);
        for f in rt.frames(t) {
            let (flags, a, b) = seqs(&f);
            assert_eq!(flags & 3, KIND_LIVE);
            assert_eq!(f[1], session);
            if flags & END_A != 0 {
                end = Some(a);
            }
            sent.push((t, a, b));
            acked = acked.max(a + 1);
        }
        t += POLL_MS as i64;
    }
    // one frame per turn, newest with the previous one
    assert!(
        sent.windows(2)
            .all(|w| w[1].1 == w[0].1 + 1 && w[1].0 > w[0].0)
    );
    assert!(sent.iter().skip(1).all(|(_, a, b)| *b == Some(a - 1)));
    // the first batch leaves at the first poll after it is built: 200 ms +
    // margin after the stream start
    assert_eq!(sent[0].0 - launch, 8_350);
    // burnout at 5 s after ignition (10.1 s) and 1 s below the threshold:
    // ~16.1 s from Launch = batch 40
    let end = end.expect("END flagged");
    assert!((39..=41).contains(&end), "end {end}");
    assert_eq!(sent.last().unwrap().1, end); // nothing after the end once acked
    let v = rt.view(t).unwrap();
    assert_eq!(v.batches_built, end + 1);
    assert_eq!(v.resends, 0);
    // the baseline (3 kg before the stream) is removed: the peak is ~3.3 kN
    let inner = rt.inner.lock().unwrap();
    let live = inner.live.as_ref().unwrap();
    let peak = live.built.iter().flatten().copied().max().unwrap();
    assert!((3250..=3310).contains(&peak), "peak {peak}");
    assert_eq!(live.built[0][0], 0);
}

#[test]
fn after_launch_the_stream_rides_out_a_lost_status() {
    // At 50 % radio loss the FC's status went missing for 5 s around the
    // ignition and the stream stopped with it, so the ignition batches never
    // left. After Launch the station keeps streaming on the last Live status
    // for LIVE_HOLD_MS, then stops.
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 40_000, 3.0);
    let last_status = launch + 6_000;
    rt.observe_status(&status(session, 3, true, 26, 0), last_status);
    let mut sent = std::collections::BTreeSet::new();
    let mut last_frame = 0;
    let mut t = last_status;
    while t < launch + 40_000 {
        for f in rt.frames(t) {
            let (_, a, b) = seqs(&f);
            sent.insert(a);
            sent.extend(b);
            last_frame = t;
        }
        t += POLL_MS as i64;
    }
    // every batch through the ignition (10.1 s: batch 10) and the burn left
    assert!((0..=30).all(|b| sent.contains(&b)), "{sent:?}");
    assert!(last_frame <= last_status + LIVE_HOLD_MS);
    assert!(last_frame > last_status + STATUS_FRESH_MS);
    assert_eq!(rt.view(t).unwrap().state, "no_status");
    // before Launch a stale status still stops everything (the upload)
    let rt = Runtime::default();
    let session = rt.begin(upload());
    rt.observe_status(&status(session, 2, true, 26, 0), launch);
    assert!(rt.frames(launch + STATUS_FRESH_MS + 1).is_empty());
}

#[test]
fn the_end_batch_is_resent_while_the_fc_lacks_it() {
    // The END batch has no next frame to carry its second copy: when its one
    // frame is lost the station resends it before it is due.
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 30_000, 3.0);
    let (mut acked, mut end, mut end_sends) = (0u16, None, Vec::new());
    let mut t = launch;
    while t < launch + 30_000 {
        rt.observe_status(&status(session, 3, true, 26, acked), t);
        for f in rt.frames(t) {
            let (flags, a, b) = seqs(&f);
            if flags & END_A != 0 {
                end = Some(a);
            }
            if end.is_some_and(|e| a == e || b == Some(e)) {
                end_sends.push(t);
            }
            // every batch arrives but the END batch's
            if end.is_none_or(|e| a < e) {
                acked = acked.max(a + 1);
            }
        }
        t += POLL_MS as i64;
    }
    let end = end.expect("END flagged");
    assert_eq!(acked, end);
    let due =
        launch + STREAM_START_MS as i64 + DELAY_MS as i64 + end as i64 * BATCH_MS + DUE_MARGIN_MS;
    assert!(end_sends.len() >= 3, "{end_sends:?}");
    assert!(end_sends.iter().all(|t| *t <= due), "{end_sends:?}");
}

#[test]
fn batches_the_fc_lacks_are_resent_in_the_second_slot_and_extra_frames() {
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 30_000, 0.0);
    // run the stream to batch 12 with the FC holding only 0..3
    let mut t = launch + 8_100 + 200 + 100;
    let mut frames = Vec::new();
    for _ in 0..13 {
        rt.observe_status(&status(session, 3, true, 26, 4), t);
        frames.push((t, rt.frames(t)));
        t += 200;
    }
    let sends_of_4: Vec<i64> = frames
        .iter()
        .flat_map(|(t, f)| f.iter().map(move |f| (*t, seqs(f))))
        .filter(|(_, (_, a, b))| *a == 4 || *b == Some(4))
        .map(|(t, _)| t)
        .collect();
    // batch 4: as the newest, as the previous one, then resent while it is
    // still useful, never after it is due at the FC
    let due_4 = launch + STREAM_START_MS as i64 + DELAY_MS as i64 + 4 * BATCH_MS + DUE_MARGIN_MS;
    assert!(sends_of_4.len() >= 3, "{sends_of_4:?}");
    assert!(sends_of_4.iter().all(|t| *t <= due_4), "{sends_of_4:?}");
    // never more than two frames in a turn, and two only every other turn
    assert!(frames.iter().all(|(_, f)| f.len() <= 2));
    assert!(frames.windows(2).all(|w| w[0].1.len() + w[1].1.len() <= 3));
    let v = rt.view(t).unwrap();
    assert!(v.resends > 0);
    assert_eq!(v.fc_acked_seq, Some(3));
    assert!(v.rows.iter().any(|r| r.label == "Frames sent / resends"));
}

#[test]
fn another_session_or_a_stopped_fc_gets_no_live_frames() {
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 12_000, 0.0);
    let t = launch + 11_000;
    rt.observe_status(&status(session.wrapping_add(1), 3, true, 26, 0), t);
    assert!(rt.frames(t).is_empty());
    for state in [6u8, 7] {
        rt.observe_status(&status(session, state, true, 26, 0), t);
        assert!(rt.frames(t).is_empty());
        assert!(!rt.fc_selected(t));
    }
    let v = rt.view(t).unwrap();
    assert_eq!(v.state, "stopped");
}

/// The whole protocol over a lossy radio: frames from [`Runtime::frames`]
/// each 200 ms turn, a modelled FC (what it holds, its status every 200 ms),
/// independent loss on both directions and 50-400 ms latency. Returns the
/// batches due after the predicted ignition that missed their play time (the
/// FC fills them from the prediction), whether ten in a row missed (the FC
/// would fall back for good) and the frames per second.
fn lossy_run(loss: f64, seed: u64) -> (usize, bool, f64) {
    let mut rng = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let rt = Runtime::default();
    let session = rt.begin(upload());
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed(&rt, launch, 30_000, 0.0);
    let fc_t0 = launch + 150; // the Launch's own uplink latency
    let mut held = [None::<i64>; LIVE_MAX as usize];
    let mut uplink: Vec<(i64, [u8; FRAME_BYTES])> = Vec::new();
    let mut downlink: Vec<(i64, [u8; STATUS_BYTES])> = Vec::new();
    let mut frames = 0usize;
    let mut t = launch;
    let end_t = launch + 30_000;
    while t < end_t {
        for ms in (t..t + POLL_MS as i64).step_by(10) {
            uplink.retain(|(at, f)| {
                if *at > ms {
                    return true;
                }
                let (_, a, b) = seqs(f);
                for s in std::iter::once(a).chain(b) {
                    held[s as usize].get_or_insert(ms);
                }
                false
            });
            downlink.retain(|(at, s)| {
                if *at > ms {
                    return true;
                }
                rt.observe_status(s, ms);
                false
            });
        }
        // the FC's status every 200 ms
        if (t - launch) % 200 == 0 {
            let next = held.iter().position(|h| h.is_none()).unwrap_or(held.len()) as u16;
            let high = held
                .iter()
                .rposition(|h| h.is_some())
                .map_or(0, |i| i as u16 + 1);
            if rand() >= loss {
                let mut s = status(session, 3, true, 26, next);
                s[4..6].copy_from_slice(&high.to_le_bytes());
                downlink.push((t + 50 + (rand() * 350.0) as i64, s));
            }
        }
        for f in rt.frames(t) {
            frames += 1;
            if rand() >= loss {
                uplink.push((t + 50 + (rand() * 350.0) as i64, f));
            }
        }
        t += POLL_MS as i64;
    }
    let end = rt.inner.lock().unwrap().live.as_ref().unwrap().end.unwrap();
    let missed: Vec<bool> = (0..=end)
        .map(|b| {
            let play = fc_t0 + DELAY_MS as i64 + STREAM_START_MS as i64 + b as i64 * BATCH_MS;
            let due_after_ignition =
                STREAM_START_MS as i64 + (b as i64 + 1) * BATCH_MS > PREDICTED_IGNITION_MS as i64;
            due_after_ignition && held[b as usize].is_none_or(|at| at > play)
        })
        .collect();
    let stopped = missed.windows(10).any(|w| w.iter().all(|m| *m));
    let stream_s = (end as f64 + 1.0) * BATCH_MS as f64 / 1000.0 + 2.0;
    (
        missed.iter().filter(|m| **m).count(),
        stopped,
        frames as f64 / stream_s,
    )
}

#[test]
fn loss_sweep_keeps_the_stream_inside_the_playback_delay() {
    // (loss, most runs that may fill a batch, most batches filled a run on
    // average, most runs that may fall back for good)
    for (loss, max_filled_runs, max_mean, max_stopped_runs) in [
        (0.0, 0, 0.0, 0),
        (0.1, 4, 0.2, 0),
        (0.3, 25, 1.5, 0),
        (0.5, 40, 8.0, 2),
    ] {
        let (mut filled_runs, mut stopped_runs, mut filled, mut rate) = (0, 0, 0usize, 0.0f64);
        for seed in 1..=40 {
            let (missed, stopped, fps) = lossy_run(loss, seed);
            filled_runs += usize::from(missed > 0);
            stopped_runs += usize::from(stopped);
            filled += missed;
            rate = rate.max(fps);
        }
        let mean = filled as f64 / 40.0;
        println!(
            "loss {:.0} %: {filled_runs}/40 runs fill a batch from the prediction ({mean:.1} batches a run), {stopped_runs}/40 fall back for good; at most {rate:.2} frames/s",
            loss * 100.0
        );
        assert!(
            filled_runs <= max_filled_runs,
            "loss {loss}: {filled_runs} runs filled"
        );
        assert!(mean <= max_mean, "loss {loss}: {mean} batches filled a run");
        assert!(
            stopped_runs <= max_stopped_runs,
            "loss {loss}: {stopped_runs} runs fell back"
        );
        // 5 frames/s base; at most one more frame every other turn
        assert!(rate <= 7.6, "loss {loss}: {rate} frames/s");
    }
}

#[test]
fn a_frame_fits_one_radio_frame_and_the_budget() {
    crate::telemetry_schema::initialize().unwrap();
    let u = upload();
    let frame = batch_frame(
        KIND_LIVE,
        1,
        (40, &u.pred[10], false),
        Some((39, &u.pred[9], false)),
    );
    let packet = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("GT_THRUST"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        1_796_000_000_000,
        std::sync::Arc::from(frame),
    )
    .unwrap();
    let wire = sedsnet::wire_format::pack_packet(&packet).len();
    println!("GT_THRUST packet: {wire} B for a {FRAME_BYTES} B payload");
    // the radio side's frame limit, and CAN link v2's two-frame (128 B) packet
    assert!(wire <= 128, "{wire}");
    // 5 frames/s plus the 4 B UART header: the base budget
    assert!((wire + 4) * 5 <= 640, "{wire}");
}
