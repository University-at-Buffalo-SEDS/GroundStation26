use super::*;
use crate::voice::{FRAME_BYTES, RADIO_SPEAKER, VoiceHub};

const FRAME: Duration = Duration::from_millis(20);

/// One 20 ms frame of a voice-like signal (two harmonics) at `dbfs` RMS.
fn voice(dbfs: f32, index: usize) -> Vec<u8> {
    let rms = FULL_SCALE * 10f32.powf(dbfs / 20.0);
    // Two equal sines have RMS = amplitude.
    (0..SAMPLES)
        .flat_map(|i| {
            let t = (index * SAMPLES + i) as f32 / 16_000.0;
            let x = rms
                * ((t * 180.0 * std::f32::consts::TAU).sin()
                    + (t * 540.0 * std::f32::consts::TAU).sin());
            (x.round().clamp(-32_768.0, 32_767.0) as i16).to_le_bytes()
        })
        .collect()
}

/// Speech-like bursts: 200 ms of voice, 100 ms of pause (zeros).
fn talking(dbfs: f32, index: usize) -> Vec<u8> {
    if index % 15 < 10 {
        voice(dbfs, index)
    } else {
        vec![0; FRAME_BYTES]
    }
}

/// Deterministic white noise at about `dbfs` RMS.
fn noise(dbfs: f32, seed: &mut u32) -> Vec<u8> {
    let rms = FULL_SCALE * 10f32.powf(dbfs / 20.0);
    (0..SAMPLES)
        .flat_map(|_| {
            *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // Uniform in [-1, 1): RMS 1/sqrt(3).
            let u = (*seed >> 8) as f32 / (1u32 << 23) as f32 - 1.0;
            ((u * rms * 3f32.sqrt()).round() as i16).to_le_bytes()
        })
        .collect()
}

fn samples(pcm: &[u8]) -> impl Iterator<Item = f32> + '_ {
    pcm.chunks_exact(2)
        .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])))
}

fn dbfs(pcm: &[u8]) -> f32 {
    let ms = samples(pcm).map(|x| x * x).sum::<f32>() / SAMPLES as f32;
    10.0 * (ms / (FULL_SCALE * FULL_SCALE)).max(1e-12).log10()
}

fn peak(pcm: &[u8]) -> f32 {
    samples(pcm).fold(0.0, |m, x| m.max(x.abs()))
}

#[test]
fn two_speakers_at_very_different_levels_land_within_a_decibel_and_a_half() {
    // A quiet microphone (-36 dBFS) and a hot one (-8 dBFS), 28 dB apart,
    // talking over each other for three seconds.
    let mut levels = Normalizer::default();
    let start = Instant::now();
    let (mut quiet, mut loud) = (Vec::new(), Vec::new());
    for i in 0..150 {
        let now = start + FRAME * i as u32;
        let mut a = talking(-36.0, i);
        let mut b = talking(-8.0, i + 7);
        levels.process(1, &mut a, now, Settings::default());
        levels.process(2, &mut b, now, Settings::default());
        // After convergence (the last second), voiced frames only.
        if i >= 100 {
            if i % 15 < 10 {
                quiet.push(dbfs(&a));
            }
            if (i + 7) % 15 < 10 {
                loud.push(dbfs(&b));
            }
        }
    }
    let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
    let (q, l) = (mean(&quiet), mean(&loud));
    assert!((q - l).abs() <= 1.5, "quiet {q:.1} dBFS, loud {l:.1} dBFS");
    for level in [q, l] {
        assert!((level + 20.0).abs() <= 1.5, "{level:.1} dBFS, target -20");
    }
}

#[test]
fn silence_and_noise_are_never_boosted_past_the_cap() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut levels = Normalizer::default();
    let mut seed = 7;
    // A quiet talker earns a large gain (about +16 dB)...
    for i in 0..100 {
        let mut frame = talking(-36.0, i);
        levels.process(1, &mut frame, start + FRAME * i as u32, settings);
        if i == 99 {
            assert!(dbfs(&frame) > -22.0, "the talker was not raised");
        }
    }
    // ...but once the 250 ms hold after its last word has passed, its pause
    // with room noise under the gate gets no boost at all, and digital
    // silence stays silent.
    for i in 100..150 {
        let now = start + FRAME * i as u32;
        let sent = noise(-56.0, &mut seed);
        let mut frame = sent.clone();
        levels.process(1, &mut frame, now, settings);
        if i >= 114 {
            assert!(
                dbfs(&frame) <= dbfs(&sent) + 0.1,
                "noise boosted in a pause"
            );
        }
        let mut zeros = vec![0; FRAME_BYTES];
        levels.process(3, &mut zeros, now, settings);
        assert!(zeros.iter().all(|b| *b == 0));
    }
    assert!((20.0 * MAX_GAIN.log10() - 18.0).abs() < 0.01);
}

/// A quiet voice with one full-scale click per frame (a high crest factor:
/// the level stays low, so the gain is high and the click must be limited).
fn clicking(dbfs: f32, index: usize, at: usize) -> Vec<u8> {
    let mut frame = voice(dbfs, index);
    frame[2 * at..2 * at + 2].copy_from_slice(&i16::MAX.to_le_bytes());
    frame
}

#[test]
fn the_limiter_keeps_the_mix_from_clipping() {
    let settings = Settings {
        enabled: true,
        target_dbfs: -12.0,
    };
    let start = Instant::now();
    // One speaker: a -40 dBFS voice with a full-scale click in every frame
    // would be raised past full scale; its frames keep under half the
    // -1 dBFS ceiling (room for a second voice).
    let mut alone = Normalizer::default();
    for i in 0..100 {
        let mut frame = clicking(-40.0, i, 100);
        alone.process(1, &mut frame, start + FRAME * i as u32, settings);
        assert!(peak(&frame) <= CEILING / 2.0 + 1.0, "{}", peak(&frame));
    }
    // Three such speakers with their clicks on the same sample: from their
    // second frame on, the frames the stream page adds together never pass
    // -1 dBFS.
    let mut mix = Normalizer::default();
    for i in 0..100 {
        let now = start + FRAME * i as u32;
        let mut frames = [
            clicking(-40.0, i, 100),
            clicking(-36.0, i + 3, 100),
            voice(-1.0, i + 5),
        ];
        for (speaker, frame) in frames.iter_mut().enumerate() {
            mix.process(speaker as u32, frame, now, settings);
        }
        if i == 0 {
            continue;
        }
        let mut loudest = 0.0f32;
        for n in 0..SAMPLES {
            let sum: f32 = frames
                .iter()
                .map(|f| f32::from(i16::from_le_bytes([f[2 * n], f[2 * n + 1]])))
                .sum();
            loudest = loudest.max(sum.abs());
        }
        assert!(loudest <= CEILING + 3.0, "frame {i}: {loudest}");
    }
}

#[test]
fn a_speaker_leaving_frees_its_state_and_the_states_stay_bounded() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut levels = Normalizer::default();
    for speaker in 1..=3 {
        levels.process(speaker, &mut voice(-30.0, 0), start, settings);
    }
    assert_eq!(levels.tracked(), 3);
    levels.forget(2);
    assert_eq!(levels.tracked(), 2);
    // A speaker that went quiet without a leave is dropped after IDLE.
    levels.process(9, &mut voice(-30.0, 0), start + IDLE, settings);
    assert_eq!(levels.tracked(), 1);
    // Never more than the fixed slots, however many speakers come and go.
    for speaker in 100..300 {
        levels.process(speaker, &mut voice(-30.0, 0), start + IDLE, settings);
    }
    assert_eq!(levels.tracked(), MAX_SPEAKERS);
    // Off: a speaker's state is dropped with its next frame (ramped back to
    // unity), the others' by the idle sweep.
    let off = Settings {
        enabled: false,
        ..settings
    };
    levels.process(299, &mut voice(-30.0, 0), start + IDLE, off);
    assert_eq!(levels.tracked(), MAX_SPEAKERS - 1);
    levels.process(1, &mut voice(-30.0, 0), start + IDLE * 2, off);
    assert_eq!(levels.tracked(), 0);
}

/// Mean output level (dBFS) of the voiced frames of `talking` in `range`.
fn voiced_mean(outputs: &[(usize, f32)], range: std::ops::Range<usize>) -> f32 {
    let picked: Vec<f32> = outputs
        .iter()
        .filter(|(i, _)| range.contains(i) && i % 15 < 10)
        .map(|(_, level)| *level)
        .collect();
    picked.iter().sum::<f32>() / picked.len() as f32
}

#[test]
fn one_loud_second_or_a_pop_does_not_set_the_level_for_good() {
    let settings = Settings::default();
    let start = Instant::now();
    // One second shouted (-6 dBFS), then 30 s of normal speech (-26 dBFS):
    // the level follows the speech down again.
    let mut levels = Normalizer::default();
    let mut out = Vec::new();
    for i in 0..1550 {
        let mut frame = talking(if i < 50 { -6.0 } else { -26.0 }, i);
        levels.process(1, &mut frame, start + FRAME * i as u32, settings);
        out.push((i, dbfs(&frame)));
    }
    let late = voiced_mean(&out, 1300..1550);
    assert!(
        (late + 20.0).abs() <= 1.5,
        "after the shout: {late:.1} dBFS"
    );
    // A single full-scale pop in steady speech: the limiter ducks the
    // next 200 ms, then the speech is back within 1.5 dB of the target
    // (the pop moved the level about 1.4 dB, which the release takes out).
    let mut levels = Normalizer::default();
    let mut out = Vec::new();
    for i in 0..300 {
        let mut frame = if i == 150 {
            voice(0.0, i)
        } else {
            talking(-30.0, i)
        };
        levels.process(1, &mut frame, start + FRAME * i as u32, settings);
        out.push((i, dbfs(&frame)));
    }
    let after = voiced_mean(&out, 165..300);
    assert!(
        (after + 20.0).abs() <= 1.5,
        "after the pop: {after:.1} dBFS"
    );
}

#[test]
fn a_loud_onset_is_limited_without_clipping() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut levels = Normalizer::default();
    // A quiet talker (+16 dB of gain) suddenly speaks 30 dB louder.
    for i in 0..100 {
        levels.process(1, &mut voice(-36.0, i), start + FRAME * i as u32, settings);
    }
    let mut frame = voice(-6.0, 100);
    levels.process(1, &mut frame, start + FRAME * 100, settings);
    let share = CEILING / 2.0;
    let clamped = samples(&frame).filter(|x| x.abs() >= share - 1.0).count();
    assert!(clamped <= 2, "{clamped} of {SAMPLES} samples clamped");
    assert!(peak(&frame) <= share + 1.0);
}

#[test]
fn steady_noise_is_not_a_voice() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut seed = 11;
    // A fan at -44 dBFS on an open microphone: no lasting boost.
    let mut fan = Normalizer::default();
    for i in 0..500 {
        let sent = noise(-44.0, &mut seed);
        let mut frame = sent.clone();
        fan.process(2, &mut frame, start + FRAME * i as u32, settings);
        let cap = 20.0 * MAX_GAIN.log10();
        assert!(dbfs(&frame) <= dbfs(&sent) + cap + 0.1);
        if i >= 250 {
            assert!(dbfs(&frame) <= dbfs(&sent) + 0.1, "frame {i} boosted");
        }
    }
    // Six such open microphones do not shrink a real talker's share.
    let mut mix = Normalizer::default();
    let mut out = Vec::new();
    for i in 0..500 {
        let now = start + FRAME * i as u32;
        for mic in 10..16 {
            mix.process(mic, &mut noise(-44.0, &mut seed), now, settings);
        }
        let mut frame = talking(-30.0, i);
        mix.process(1, &mut frame, now, settings);
        out.push((i, dbfs(&frame)));
    }
    let talker = voiced_mean(&out, 400..500);
    assert!((talker + 20.0).abs() <= 1.5, "talker {talker:.1} dBFS");
}

#[test]
fn digital_silence_does_not_open_the_floor_to_noise() {
    // Two seconds of zeros (a client mute, Opus DTX, a closed radio
    // squelch), then a -44 dBFS fan or hiss: the floor learns it within
    // about 2 s, so from 3 s on it gets no boost.
    let settings = Settings::default();
    let start = Instant::now();
    let mut seed = 23;
    let mut levels = Normalizer::default();
    for i in 0..100 {
        levels.process(
            4,
            &mut vec![0; FRAME_BYTES],
            start + FRAME * i as u32,
            settings,
        );
    }
    for i in 100..700 {
        let sent = noise(-44.0, &mut seed);
        let mut frame = sent.clone();
        levels.process(4, &mut frame, start + FRAME * i as u32, settings);
        if i >= 250 {
            assert!(dbfs(&frame) <= dbfs(&sent) + 0.1, "frame {i} boosted");
        }
    }
}

#[test]
fn a_returning_speaker_starts_fresh_after_idle() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut levels = Normalizer::default();
    for i in 0..50 {
        levels.process(1, &mut talking(-6.0, i), start + FRAME * i as u32, settings);
    }
    // Back after more than IDLE without a frame, at a normal level.
    let back = start + FRAME * 50 + IDLE;
    let mut out = Vec::new();
    for i in 0..60 {
        let mut frame = talking(-30.0, i);
        levels.process(1, &mut frame, back + FRAME * i as u32, settings);
        out.push((i, dbfs(&frame)));
    }
    let level = voiced_mean(&out, 15..60);
    assert!((level + 20.0).abs() <= 2.0, "{level:.1} dBFS");
}

#[test]
fn turning_levelling_off_ramps_back_to_unity() {
    let settings = Settings::default();
    let start = Instant::now();
    let mut levels = Normalizer::default();
    for i in 0..100 {
        levels.process(1, &mut voice(-36.0, i), start + FRAME * i as u32, settings);
    }
    let off = Settings {
        enabled: false,
        ..settings
    };
    // The first frame after off moves from the levelled gain to unity...
    let sent = voice(-36.0, 100);
    let mut frame = sent.clone();
    levels.process(1, &mut frame, start + FRAME * 100, off);
    let head = |pcm: &[u8]| samples(pcm).take(40).map(f32::abs).sum::<f32>();
    let tail = |pcm: &[u8]| samples(pcm).skip(310).map(f32::abs).sum::<f32>();
    assert!(head(&frame) > 3.0 * head(&sent), "no ramp: a step to unity");
    assert!((tail(&frame) / tail(&sent) - 1.0).abs() < 0.25);
    // ...and from then on the stream carries the frame as sent.
    let sent = voice(-36.0, 101);
    let mut frame = sent.clone();
    levels.process(1, &mut frame, start + FRAME * 101, off);
    assert_eq!(frame, sent);
}

#[tokio::test]
async fn a_crew_member_leaving_the_call_frees_its_stream_state() {
    use super::super::tests::{join, station, talk};
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message as Wire;
    let station = station().await;
    station.hub.set_mix(true, true).await;
    let (mut bob, bob_id) = join(&station, "bob-laptop", "pcm16").await;
    talk(&mut bob, true).await;
    for i in 0..100 {
        let tracked = station.hub.history.lock().await.levels.tracked();
        if tracked == 1 {
            break;
        }
        assert!(i < 99, "bob never reached the stream");
        // One frame per 20 ms, as a microphone sends (the call's rate limit).
        bob.send(Wire::Binary(voice(-30.0, i).into()))
            .await
            .unwrap();
        tokio::time::sleep(FRAME).await;
    }
    station
        .hub
        .history
        .lock()
        .await
        .frames
        .iter()
        .find(|f| f.speaker == bob_id)
        .expect("bob's frame in the stream");
    bob.close(None).await.unwrap();
    for _ in 0..200 {
        if station.hub.history.lock().await.levels.tracked() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(station.hub.history.lock().await.levels.tracked(), 0);
}

#[tokio::test]
async fn the_call_hears_the_microphone_as_sent_while_the_stream_is_levelled() {
    use super::super::tests::{frames_within, join, station, talk};
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message as Wire;
    let station = station().await;
    station.hub.set_mix(true, false).await;
    let (mut ada, _) = join(&station, "ada-phone", "pcm16").await;
    let (mut bob, bob_id) = join(&station, "bob-laptop", "pcm16").await;
    talk(&mut bob, true).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sent: Vec<Vec<u8>> = (0..30).map(|i| voice(-36.0, i)).collect();
    for frame in &sent {
        bob.send(Wire::Binary(frame.clone().into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The call: every frame byte for byte as Bob's microphone sent it.
    let heard: Vec<Vec<u8>> = frames_within(&mut ada, Duration::from_millis(600))
        .await
        .into_iter()
        .filter(|(id, _)| *id == bob_id)
        .map(|(_, pcm)| pcm)
        .collect();
    assert!(heard.len() >= 10, "{} frames", heard.len());
    for frame in &heard {
        assert!(sent.contains(frame), "the call's audio was changed");
    }
    // The stream: the same voice raised to about -20 dBFS.
    let history = station.hub.history.lock().await;
    let stream: Vec<&Vec<u8>> = history
        .frames
        .iter()
        .filter(|f| f.speaker == bob_id)
        .map(|f| &f.pcm)
        .collect();
    assert!(!stream.is_empty());
    let last = stream.last().unwrap();
    assert!((dbfs(last) + 20.0).abs() <= 1.5, "{:.1} dBFS", dbfs(last));
}

#[tokio::test]
async fn commentary_and_radio_are_each_levelled_as_their_own_speaker() {
    let hub = VoiceHub::default();
    hub.set_mix(true, true).await;
    for i in 0..50 {
        hub.capture(RADIO_SPEAKER, &voice(-34.0, i)).await;
        hub.capture_program(5, &voice(-10.0, i)).await;
        hub.capture_program(6, &voice(-28.0, i)).await;
    }
    let history = hub.history.lock().await;
    assert_eq!(history.levels.tracked(), 3);
    for speaker in [RADIO_SPEAKER, 5, 6] {
        let last = history
            .frames
            .iter()
            .rev()
            .find(|f| f.speaker == speaker)
            .unwrap();
        assert!(
            (dbfs(&last.pcm) + 20.0).abs() <= 1.5,
            "speaker {speaker}: {:.1} dBFS",
            dbfs(&last.pcm)
        );
    }
}

#[tokio::test]
async fn the_station_setting_turns_levelling_off_and_sets_its_target() {
    use crate::station_parameters as p;
    p::reset_for_test();
    assert_eq!(Settings::current(), Settings::default());
    let hub = VoiceHub::default();
    hub.set_mix(true, false).await;
    p::set_for_test(p::STREAM_VOICE_LEVEL_DBFS, -14.0);
    for i in 0..50 {
        hub.capture(1, &voice(-30.0, i)).await;
    }
    let last = hub.history.lock().await.frames.back().unwrap().pcm.clone();
    assert!((dbfs(&last) + 14.0).abs() <= 1.5, "{:.1} dBFS", dbfs(&last));
    p::set_for_test(p::STREAM_VOICE_LEVELLING, 0.0);
    // One frame ramps back to unity, then frames are as sent.
    hub.capture(1, &voice(-34.0, 50)).await;
    let sent = voice(-34.0, 51);
    hub.capture(1, &sent).await;
    assert_eq!(hub.history.lock().await.frames.back().unwrap().pcm, sent);
    assert_eq!(hub.history.lock().await.levels.tracked(), 0);
    // Served as an on/off switch, not a number field.
    let list = serde_json::to_value(p::Store::default().list(None)).unwrap();
    let row = list["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == p::STREAM_VOICE_LEVELLING)
        .unwrap()
        .clone();
    assert_eq!(row["control"], "boolean");
    assert_eq!(row["choices"].as_array().unwrap().len(), 2);
    assert_eq!(row["default"], 1.0);
    p::reset_for_test();
}

/// Cost per 20 ms frame (release build):
/// `cargo test --release -p groundstation_backend normalize_cost -- --ignored --nocapture`.
#[test]
#[ignore = "measurement, run by hand"]
fn normalize_cost() {
    let settings = Settings::default();
    let frames: Vec<Vec<u8>> = (0..64)
        .map(|i| talking(-30.0 + (i % 7) as f32, i))
        .collect();
    for speakers in [1usize, 8, 24] {
        let mut levels = Normalizer::default();
        let mut work: Vec<Vec<u8>> = (0..speakers).map(|_| vec![0; FRAME_BYTES]).collect();
        let rounds = 20_000usize;
        let start = Instant::now();
        let t0 = std::time::Instant::now();
        for round in 0..rounds {
            let now = start + FRAME * round as u32;
            for (speaker, buffer) in work.iter_mut().enumerate() {
                buffer.copy_from_slice(&frames[(round + speaker) % frames.len()]);
                levels.process(speaker as u32, buffer, now, settings);
            }
        }
        let elapsed = t0.elapsed();
        let per_round = elapsed.as_secs_f64() / rounds as f64;
        println!(
            "normalize_cost speakers={speakers}: {:.2} µs per 20 ms round ({:.2} µs per speaker frame), {:.4}% of one core",
            per_round * 1e6,
            per_round * 1e6 / speakers as f64,
            per_round / 0.020 * 100.0
        );
        std::hint::black_box(&work);
    }
}
