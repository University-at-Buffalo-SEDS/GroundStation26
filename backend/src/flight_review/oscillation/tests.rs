//! The oscillation review on synthetic stand burns (invented values only).
use super::*;
use crate::burn_report::tests::{Stand, T0, burn};
use crate::spectral::tests::Noise;
use std::f64::consts::PI;

/// A made-up thrust profile, N: ramp, slow decay, tail-off.
fn profile(t: f64) -> f64 {
    if t < 0.1 {
        0.0
    } else if t < 0.3 {
        2200.0 * (t - 0.1) / 0.2
    } else if t < 4.0 {
        2200.0 - 400.0 * (t - 0.3) / 3.7
    } else if t < 5.0 {
        1800.0 * (5.0 - t)
    } else {
        0.0
    }
}

/// What to put on top of the clean stand readings.
#[derive(Clone, Copy)]
pub(crate) struct Shake {
    pub(crate) hz: f64,
    /// Oscillation of the thrust cell during the burn, kg.
    pub(crate) burn_kg: f64,
    /// ... and before ignition (a stand that is ringing), kg.
    pub(crate) quiet_kg: f64,
    pub(crate) noise_kg: f64,
    /// Logging rate; `uneven` rounds times to whole milliseconds.
    pub(crate) rate_hz: f64,
}

pub(crate) const SHAKE: Shake = Shake {
    hz: 37.0,
    burn_kg: 3.0,
    quiet_kg: 0.0,
    noise_kg: 0.3,
    rate_hz: 1000.0,
};

/// A stand burn as recorded by the DAQ SD file, with the main valve opening
/// at `T0`.
pub(crate) fn inputs(shake: Shake) -> Inputs {
    let stand = Stand {
        hanging_kg: 40.0,
        prop_kg: 6.0,
        tare: -34.0,
        gap_s: 0.03,
        hz: shake.rate_hz,
    };
    let (k1k, k50, _) = burn(&stand, profile);
    let mut noise = Noise::new(7);
    let ms = |t: f64| T0 + (t * 1000.0).round() as i64;
    let mut out = Inputs {
        valve_open_ms: vec![T0],
        ..Inputs::default()
    };
    let kg1000: Vec<Sample> = k1k
        .iter()
        .map(|(t, v)| {
            let amplitude = if (0.3..5.0).contains(t) {
                shake.burn_kg
            } else if *t < 0.0 {
                shake.quiet_kg
            } else {
                0.0
            };
            Sample {
                t_ms: ms(*t),
                value: v + amplitude * (2.0 * PI * shake.hz * t).sin() + noise.next(shake.noise_kg),
                source: Source::DaqSd,
            }
        })
        .collect();
    let kg50: Vec<Sample> = k50
        .iter()
        .map(|(t, v)| Sample {
            t_ms: ms(*t),
            value: v + noise.next(shake.noise_kg / 3.0),
            source: Source::DaqSd,
        })
        .collect();
    out.channels.insert(Channel::Kg1000, kg1000);
    out.channels.insert(Channel::Kg50, kg50);
    out
}

pub(crate) fn ctx() -> Context {
    Context {
        source_id: "launch.synthetic".into(),
        label: "Synthetic burn".into(),
        settings_origin: "default".into(),
        ..Context::default()
    }
}

fn kg1000(a: &Analysis) -> &ChannelResult {
    a.channels.iter().find(|c| c.key == "kg1000").unwrap()
}

fn near_37(c: &ChannelResult) -> Option<&PeakRow> {
    let res = c.resolution_hz.unwrap();
    c.peaks.iter().find(|p| (p.freq_hz - 37.0).abs() <= res)
}

#[test]
fn finds_a_37_hz_oscillation_in_the_burn_and_notching_it_keeps_the_impulse() {
    let rec = inputs(SHAKE);
    let a = analyze(&rec, &Settings::default(), ctx()).unwrap();
    assert_eq!(a.window.id, "burn");
    assert!(a.window.to_s > 4.5 && a.window.to_s < 5.5, "{:?}", a.window);
    let c = kg1000(&a);
    assert_eq!(c.sample_rate_hz, Some(1000.0));
    assert!(!c.resampled && c.error.is_none());
    let res = c.resolution_hz.unwrap();
    assert!(res > 0.0 && res < 2.0, "{res}");
    let peak = near_37(c).unwrap_or_else(|| panic!("no 37 Hz peak: {:?}", c.peaks));
    assert!((peak.amplitude - 3.0).abs() < 0.6, "{}", peak.amplitude);
    assert!(peak.narrow && peak.likely_stand_resonance, "{peak:?}");
    assert!(!peak.reasons.is_empty());
    // The strongest listed peak is the oscillation.
    assert_eq!(c.peaks[0].freq_hz, peak.freq_hz);
    assert!(
        a.suggested_notches
            .iter()
            .any(|n| (n.freq_hz - 37.0).abs() <= res)
    );
    // The recommended filter is on by default: it notches the oscillation.
    assert_eq!(a.mode, FilterMode::Auto);
    assert_eq!(a.mode_label, "Recommended");
    assert!(a.applied && peak.notched, "{peak:?}");
    assert!(a.filter_label.starts_with("Notch 37"), "{}", a.filter_label);
    assert!(a.recommended.envelope_bandwidth_hz.unwrap() < 10.0);
    assert!(a.recommended.notches[0].freq_hz > a.recommended.notch_from_hz.unwrap());
    assert!(
        a.impulse_change_pct.unwrap().abs() < 0.5,
        "{:?}",
        a.impulse_change_pct
    );
    assert_eq!(c.window_name, "Blackman-Harris (4-term)");
    assert!((c.enbw_bins.unwrap() - 2.004).abs() < 0.01);
    assert!((c.effective_resolution_hz.unwrap() - c.enbw_bins.unwrap() * res).abs() < 1e-3);
    // The spectrum is served at even 0.1 Hz steps up to the Nyquist frequency.
    assert!(
        (c.step_hz.unwrap() - 0.1f64.max(res)).abs() < 1e-4,
        "{:?}",
        c.step_hz
    );
    let last = c.spectrum.last().unwrap()[0];
    assert!(last > 499.0 && last <= 500.0, "{last}");
    assert!(c.spectrum.len() > 2000);
    // Off: nothing is filtered or derived.
    let off = analyze(
        &rec,
        &Settings {
            mode: FilterMode::Off,
            ..Settings::default()
        },
        ctx(),
    )
    .unwrap();
    let oc = kg1000(&off);
    assert!(
        oc.filtered.is_empty()
            && off.derived.is_empty()
            && off.filter_label.is_empty()
            && !off.applied
    );
    assert!(oc.peaks.iter().all(|p| !p.notched));
    // Window spectra and the spectrogram come with the analysis.
    let ids: Vec<&str> = c.window_spectra.iter().map(|w| w.id.as_str()).collect();
    assert_eq!(ids, ["pre", "burn", "tail"]);
    let sg = c.spectrogram.as_ref().unwrap();
    assert!(
        (sg.segment_s - 0.5).abs() < 1e-9 && (sg.overlap - 0.75).abs() < 0.01,
        "{} {}",
        sg.segment_s,
        sg.overlap
    );
    assert_eq!(sg.db.len(), sg.times_s.len());
    assert!(sg.db.iter().all(|col| col.len() == sg.freqs_hz.len()));

    let settings = Settings {
        mode: FilterMode::Manual,
        notches: vec![peak.suggested_notch],
        ..Settings::default()
    };
    let f = analyze(&rec, &settings, ctx()).unwrap();
    let c = kg1000(&f);
    assert_eq!(c.filtered.len(), c.raw.len());
    assert!(f.filter_label.starts_with("Notch 37"), "{}", f.filter_label);
    // The filtered spectrum no longer holds the peak.
    let bin = c
        .spectrum_filtered
        .iter()
        .min_by(|x, y| (x[0] - 37.0).abs().total_cmp(&(y[0] - 37.0).abs()))
        .unwrap();
    assert!(bin[1] < 0.1 * peak.amplitude, "{bin:?}");
    let impulse = f.derived.iter().find(|d| d.key == "total_impulse").unwrap();
    assert!(impulse.change_pct.unwrap().abs() < 0.5, "{impulse:?}");
    assert!(impulse.flag.is_none());
    for key in [
        "peak_thrust",
        "total_impulse",
        "burn_time",
        "average_thrust",
    ] {
        assert!(f.derived.iter().any(|d| d.key == key), "{key}");
    }
    assert!(!f.thrust_raw.is_empty() && f.thrust_raw.len() == f.thrust_filtered.len());
}

#[test]
fn a_peak_also_ringing_before_ignition_is_flagged_as_the_stand() {
    let rec = inputs(Shake {
        quiet_kg: 0.5,
        ..SHAKE
    });
    let a = analyze(&rec, &Settings::default(), ctx()).unwrap();
    assert_eq!(a.reference_window.as_ref().unwrap().id, "pre");
    let peak = near_37(kg1000(&a)).unwrap();
    assert_eq!(peak.in_reference_window, Some(true));
    assert!(
        peak.reasons.iter().any(|r| r.contains("before ignition")),
        "{:?}",
        peak.reasons
    );
    // The quiet window itself, compared against the burn.
    let pre = analyze(
        &rec,
        &Settings {
            window: "pre".into(),
            ..Settings::default()
        },
        ctx(),
    )
    .unwrap();
    assert_eq!(pre.reference_window.as_ref().unwrap().id, "burn");
    assert_eq!(
        near_37(kg1000(&pre)).unwrap().in_reference_window,
        Some(true)
    );
    // Without it, the burn peak is flagged by its sharpness alone.
    let a = analyze(&inputs(SHAKE), &Settings::default(), ctx()).unwrap();
    assert_eq!(
        near_37(kg1000(&a)).unwrap().in_reference_window,
        Some(false)
    );
}

#[test]
fn uneven_timestamps_are_resampled_and_said_so() {
    let rec = inputs(Shake {
        rate_hz: 600.0,
        ..SHAKE
    });
    let a = analyze(&rec, &Settings::default(), ctx()).unwrap();
    let c = kg1000(&a);
    assert!(c.resampled);
    assert!(
        (c.sample_rate_hz.unwrap() - 600.0).abs() < 1.0,
        "{:?}",
        c.sample_rate_hz
    );
    assert!(
        c.notes.iter().any(|n| n.contains("resampled")),
        "{:?}",
        c.notes
    );
    assert!(near_37(c).is_some(), "{:?}", c.peaks);
}

#[test]
fn a_short_window_says_why_there_is_no_spectrum() {
    let rec = inputs(SHAKE);
    let settings = Settings {
        window: "custom".into(),
        custom_from_s: Some(1.0),
        custom_to_s: Some(1.01),
        ..Settings::default()
    };
    let a = analyze(&rec, &settings, ctx()).unwrap();
    assert_eq!((a.window.from_s, a.window.to_s), (1.0, 1.01));
    let c = kg1000(&a);
    assert!(
        c.error.as_deref().unwrap().contains("at least 16"),
        "{:?}",
        c.error
    );
    assert!(c.spectrum.is_empty() && c.peaks.is_empty());
    // A custom window needs both ends, in order, inside the span.
    for bad in [
        Settings {
            window: "custom".into(),
            ..Settings::default()
        },
        Settings {
            window: "custom".into(),
            custom_from_s: Some(2.0),
            custom_to_s: Some(1.0),
            ..Settings::default()
        },
        Settings {
            window: "custom".into(),
            custom_from_s: Some(-20.0),
            custom_to_s: Some(1.0),
            ..Settings::default()
        },
        Settings {
            window: "later".into(),
            ..Settings::default()
        },
        Settings {
            notches: vec![Notch {
                freq_hz: 37.0,
                q: 0.0,
            }],
            ..Settings::default()
        },
        Settings {
            lowpass_hz: Some(-1.0),
            ..Settings::default()
        },
        Settings {
            mode: FilterMode::Manual,
            ..Settings::default()
        },
    ] {
        assert!(analyze(&rec, &bad, ctx()).is_err(), "{bad:?}");
    }
}

#[test]
fn a_quiet_stand_has_no_peaks() {
    let silent = Shake {
        burn_kg: 0.0,
        noise_kg: 0.0,
        ..SHAKE
    };
    let pre = Settings {
        window: "pre".into(),
        ..Settings::default()
    };
    let a = analyze(&inputs(silent), &pre, ctx()).unwrap();
    for c in &a.channels {
        assert!(c.peaks.is_empty(), "{}: {:?}", c.key, c.peaks);
        assert!(
            c.notes.iter().any(|n| n.starts_with("No peak")),
            "{:?}",
            c.notes
        );
    }
    let noisy = Shake {
        burn_kg: 0.0,
        ..SHAKE
    };
    let a = analyze(&inputs(noisy), &pre, ctx()).unwrap();
    assert!(
        a.channels.iter().all(|c| c.peaks.is_empty()),
        "{:?}",
        a.channels[0].peaks
    );
    assert!(a.suggested_notches.is_empty());
}

#[test]
fn the_recorded_samples_are_never_changed() {
    let rec = inputs(SHAKE);
    let before = rec.channels.clone();
    let settings = Settings {
        mode: FilterMode::Manual,
        notches: vec![Notch {
            freq_hz: 37.0,
            q: 10.0,
        }],
        lowpass_hz: Some(120.0),
        ..Settings::default()
    };
    let a = analyze(&rec, &settings, ctx()).unwrap();
    assert_eq!(rec.channels, before);
    // The raw series is the recording; the filtered one is a separate copy.
    let c = kg1000(&a);
    let recorded: std::collections::HashMap<i64, f64> = before[&Channel::Kg1000]
        .iter()
        .map(|s| (s.t_ms, s.value))
        .collect();
    for [t, v] in c.raw.iter().take(200) {
        let at = T0 + (t * 1000.0).round() as i64;
        assert!(
            (recorded[&at] - v).abs() < 1e-3,
            "{t}: {v} vs {}",
            recorded[&at]
        );
    }
    assert!(
        c.raw
            .iter()
            .zip(&c.filtered)
            .any(|(r, f)| (r[1] - f[1]).abs() > 0.5)
    );
    assert_eq!(c.filters_applied.len(), 2);
}

#[test]
fn an_impulse_change_above_the_limit_is_flagged() {
    let rec = inputs(SHAKE);
    let rel = |c: Channel| -> Vec<(f64, f64)> {
        rec.channels[&c]
            .iter()
            .map(|s| ((s.t_ms - T0) as f64 / 1000.0, s.value))
            .collect()
    };
    let raw = thrust::extract(
        &rel(Channel::Kg1000),
        &rel(Channel::Kg50),
        &thrust::Config::default(),
    )
    .unwrap();
    let mut off = raw.clone();
    off.total_impulse_ns *= 1.02;
    let rows = derived_rows(&raw, &off, &Thresholds::default());
    let impulse = rows.iter().find(|r| r.key == "total_impulse").unwrap();
    assert!((impulse.change_pct.unwrap() - 2.0).abs() < 1e-6);
    assert!(impulse.flag.as_deref().unwrap().contains("more than 1 %"));
    let mut close = raw.clone();
    close.total_impulse_ns *= 1.004;
    let rows = derived_rows(&raw, &close, &Thresholds::default());
    assert!(rows.iter().all(|r| r.flag.is_none()));
}

#[test]
fn a_filter_above_a_channels_nyquist_is_left_out_with_a_note() {
    let rec = inputs(Shake {
        rate_hz: 50.0,
        burn_kg: 0.0,
        ..SHAKE
    });
    let settings = Settings {
        mode: FilterMode::Manual,
        notches: vec![Notch {
            freq_hz: 37.0,
            q: 10.0,
        }],
        ..Settings::default()
    };
    let a = analyze(&rec, &settings, ctx()).unwrap();
    let c = kg1000(&a);
    assert!(c.filters_applied.is_empty() && c.filtered.is_empty());
    assert!(
        c.notes.iter().any(|n| n.contains("left out")),
        "{:?}",
        c.notes
    );
}

#[test]
fn thinning_keeps_the_envelope() {
    let pts: Vec<(f64, f64)> = (0..20_000)
        .map(|i| (i as f64 * 0.001, (2.0 * PI * 37.0 * i as f64 * 0.001).sin()))
        .collect();
    let thin = thin(&pts, 1000);
    assert!(thin.len() <= 1002);
    let max = thin.iter().map(|p| p[1]).fold(f64::MIN, f64::max);
    let min = thin.iter().map(|p| p[1]).fold(f64::MAX, f64::min);
    assert!(max > 0.99 && min < -0.99);
    assert!(thin.windows(2).all(|w| w[0][0] <= w[1][0]));
}

#[test]
fn saved_settings_round_trip_per_recording() {
    let root = crate::burn_report::tests::temp_root("oscillation-settings");
    let settings = Settings {
        mode: FilterMode::Manual,
        notches: vec![Notch {
            freq_hz: 37.0,
            q: 12.0,
        }],
        ..Settings::default()
    };
    assert!(routes::read_saved(&root, "launch.a").is_none());
    let saved = routes::write_saved(&root, "launch.a", &settings, "administrator", 5).unwrap();
    assert_eq!(saved.saved_by, "administrator");
    let (back, info) = routes::read_saved(&root, "launch.a").unwrap();
    assert_eq!(back, settings);
    assert_eq!(info.saved_ms, 5);
    // Ids that look alike never share a file.
    assert_ne!(
        routes::settings_path(&root, "launch.a"),
        routes::settings_path(&root, "launch_a")
    );
    assert!(routes::read_saved(&root, "launch_a").is_none());
    // Older or partial files read with defaults for missing fields.
    let partial: Settings = serde_json::from_str(r#"{"notches":[{"freq_hz":40,"q":8}]}"#).unwrap();
    assert_eq!(partial.window, "burn");
    assert_eq!(partial.mode, FilterMode::Auto);
    assert_eq!(partial.thresholds, Thresholds::default());
    let _ = std::fs::remove_dir_all(&root);
}

/// The routes on a saved test-fire capture: viewers read and preview but
/// cannot save; an administrator saves; the capture's files are untouched.
#[tokio::test]
async fn routes_serve_preview_and_guard_the_save() {
    use crate::fire_archive::tests::{call, http_state};
    use axum::http::StatusCode;
    let state = http_state().await;
    let root = crate::recording_export::directory(&state);
    let name = "2027-02-01_10-00-00_oscillation";
    let folder = crate::burn_report::tests::capture_folder(&root, name, "test_fire", true).await;
    let snapshot = |dir: &std::path::Path| -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap().flatten() {
                let p = entry.path();
                let name = p.display().to_string();
                if p.is_dir() {
                    stack.push(p);
                } else if name.ends_with("-wal") || name.ends_with("-shm") {
                    // SQLite's write-ahead sidecars come and go with any
                    // reader; the database file itself is compared.
                    continue;
                } else {
                    files.push((name, std::fs::read(&p).unwrap()));
                }
            }
        }
        files.sort();
        files
    };
    let before = snapshot(&folder);
    let id = crate::recording_store::RecordingId::event_id(
        crate::recording_store::EventKind::Launch,
        name,
    );
    let base = format!("/api/flight_review/recording/{id}/oscillation");
    let (status, _) = call(&state, "GET", &base, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = call(&state, "GET", &base, Some("viewer-token"), "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["format"], FORMAT);
    assert_eq!(body["can_save"], false);
    assert_eq!(body["settings_origin"], "default");
    assert_eq!(body["channels"][0]["key"], "kg1000");
    assert_eq!(body["channels"][0]["unit"], "kg");
    let filter = r#"{"window":"burn","mode":"manual","notches":[{"freq_hz":20.0,"q":5.0}]}"#;
    let (status, body) = call(
        &state,
        "POST",
        &format!("{base}/preview"),
        Some("viewer-token"),
        filter,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settings_origin"], "request");
    assert_eq!(body["derived"].as_array().unwrap().len(), 4);
    let (status, _) = call(
        &state,
        "PUT",
        &format!("{base}/settings"),
        Some("viewer-token"),
        filter,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &state,
        "PUT",
        &format!("{base}/settings"),
        Some("op-token"),
        filter,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &state,
        "PUT",
        &format!("{base}/settings"),
        Some("admin-token"),
        r#"{"window":"custom"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = call(
        &state,
        "PUT",
        &format!("{base}/settings"),
        Some("admin-token"),
        filter,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settings_origin"], "saved");
    assert_eq!(body["can_save"], true);
    let (_, body) = call(&state, "GET", &base, Some("viewer-token"), "").await;
    assert_eq!(body["settings_origin"], "saved");
    assert_eq!(body["saved"]["saved_by"], "administrator");
    assert_eq!(body["settings"]["notches"][0]["freq_hz"], 20.0);
    assert_eq!(snapshot(&folder), before, "the recording is never written");
}

#[test]
fn a_broad_ripple_gets_a_lowpass_above_the_thrust_bandwidth() {
    // No single resonance, but the thrust cell swings by several kg over
    // many frequencies: the recommended filter is a low-pass.
    let rec = inputs(Shake {
        burn_kg: 0.0,
        noise_kg: 16.0,
        ..SHAKE
    });
    let a = analyze(&rec, &Settings::default(), ctx()).unwrap();
    let bw = a.recommended.envelope_bandwidth_hz.unwrap();
    let lp = a
        .recommended
        .lowpass_hz
        .unwrap_or_else(|| panic!("{:?}", a.recommended));
    assert!(
        lp >= 4.0 * bw && lp <= 200.0,
        "{lp} for a bandwidth of {bw}"
    );
    assert!(a.recommended.notches.is_empty());
    assert!(
        a.recommended
            .reasons
            .iter()
            .any(|r| r.starts_with("Low-pass"))
    );
    assert!(
        a.applied && a.filter_label.starts_with("Low-pass"),
        "{}",
        a.filter_label
    );
    let impulse = a.derived.iter().find(|d| d.key == "total_impulse").unwrap();
    assert!(impulse.change_pct.unwrap().abs() < 1.0, "{impulse:?}");
}
