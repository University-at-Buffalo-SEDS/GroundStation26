//! Custom FFT runs on a synthetic stand burn (invented values only).
use super::custom::*;
use super::tests::{SHAKE, Shake, inputs};
use super::*;
use crate::spectral::estimate::Method;
use crate::spectral::window::WindowKind;

fn reference(rec: &Inputs) -> (i64, f64) {
    let (t0, _, end) = burn_reference(rec).unwrap();
    (t0, end)
}

fn run_on(rec: &Inputs, spec: &RunSpec) -> Result<RunData, String> {
    let (t0, end) = reference(rec);
    run(rec, None, t0, end, spec)
}

#[test]
fn the_default_run_reads_the_oscillation_and_says_how_it_was_made() {
    let rec = inputs(SHAKE);
    let d = run_on(&rec, &RunSpec::default()).unwrap();
    let r = &d.result;
    assert_eq!((r.unit.as_str(), r.value_unit.as_str()), ("kg", "kg"));
    assert_eq!(r.plan.window, "Blackman-Harris (4-term)");
    assert_eq!(r.plan.method, "single");
    assert_eq!(r.plan.averages, 1);
    assert!(r.plan.fft_size >= 4 * r.plan.samples);
    assert!(r.spectrum.len() <= MAX_RUN_POINTS + 1);
    let top = r
        .spectrum
        .iter()
        .filter(|p| p[0] > 10.0)
        .max_by(|a, b| a[1].total_cmp(&b[1]))
        .unwrap();
    assert!(
        (top[0] - 37.0).abs() < 0.2 && (top[1] - 3.0).abs() < 0.3,
        "{top:?}"
    );
    assert_eq!(r.sources, ["daq_sd"]);
    // The plan the form shows before running is the run's own.
    let p = plan(&RunSpec::default(), r.plan.sample_rate_hz, r.plan.samples).unwrap();
    assert_eq!(
        (p.fft_size, p.bins, p.averages),
        (r.plan.fft_size, r.plan.bins, r.plan.averages)
    );
}

#[test]
fn every_window_method_and_scale_runs_with_its_corrections() {
    let rec = inputs(SHAKE);
    for w in crate::spectral::window::ALL {
        for (method, scale) in [
            (Method::Single, Scale::Amplitude),
            (Method::Welch, Scale::Psd),
            (Method::Multitaper, Scale::Psd),
        ] {
            let spec = RunSpec {
                window: w,
                method,
                scale,
                segment_s: 1.0,
                confidence_pct: Some(95.0),
                ..RunSpec::default()
            };
            let d = run_on(&rec, &spec).unwrap_or_else(|e| panic!("{w:?} {method:?}: {e}"));
            let c = d.result.confidence.as_ref().unwrap();
            assert!(c.lower < 1.0 && c.upper > 1.0, "{c:?}");
            if scale == Scale::Psd {
                assert_eq!(d.result.value_unit, "kg²/Hz");
            }
        }
    }
    let welch = run_on(
        &rec,
        &RunSpec {
            method: Method::Welch,
            segment_s: 1.0,
            overlap_pct: 50.0,
            ..RunSpec::default()
        },
    )
    .unwrap();
    assert!(welch.result.plan.averages >= 8, "{:?}", welch.result.plan);
    assert!((welch.result.plan.resolution_hz - 1.0).abs() < 1e-6);
}

#[test]
fn impossible_settings_are_refused_before_running() {
    let rec = inputs(SHAKE);
    let long = RunSpec {
        method: Method::Welch,
        segment_s: 20.0,
        ..RunSpec::default()
    };
    assert!(
        run_on(&rec, &long)
            .unwrap_err()
            .contains("longer than the range")
    );
    let bad = [
        RunSpec {
            overlap_pct: 95.0,
            method: Method::Welch,
            ..RunSpec::default()
        },
        RunSpec {
            pad: 0,
            ..RunSpec::default()
        },
        RunSpec {
            signal: "thrust".into(),
            ..RunSpec::default()
        },
        RunSpec {
            source: "radio".into(),
            ..RunSpec::default()
        },
        RunSpec {
            range: "custom".into(),
            from_s: Some(3.0),
            to_s: Some(1.0),
            ..RunSpec::default()
        },
        RunSpec {
            window: WindowKind::Kaiser,
            kaiser_beta: 80.0,
            ..RunSpec::default()
        },
        RunSpec {
            cross_signal: Some("kg1000".into()),
            ..RunSpec::default()
        },
        RunSpec {
            zoom_from_hz: Some(40.0),
            zoom_to_hz: Some(30.0),
            ..RunSpec::default()
        },
        RunSpec {
            method: Method::Multitaper,
            nw: 2.0,
            tapers: 6,
            ..RunSpec::default()
        },
    ];
    for spec in bad {
        assert!(run_on(&rec, &spec).is_err(), "{spec:?}");
    }
    // Coherence with one average says nothing and is refused in the plan.
    let cross = RunSpec {
        cross_signal: Some("kg50".into()),
        ..RunSpec::default()
    };
    assert!(
        plan(&cross, 1000.0, 5000)
            .unwrap_err()
            .contains("two averages")
    );
    // A source the recording does not hold is offered with its reason.
    let (t0, _) = reference(&rec);
    let o = options(&rec, None, t0);
    let kg1000 = o.signals.iter().find(|s| s.key == "kg1000").unwrap();
    let network = kg1000.sources.iter().find(|s| s.id == "network").unwrap();
    assert!(!network.available && network.reason.as_deref().unwrap().contains("network"));
    let sd = kg1000.sources.iter().find(|s| s.id == "sd").unwrap();
    assert!(sd.available && (sd.sample_rate_hz.unwrap() - 1000.0).abs() < 1e-6);
    assert_eq!(o.windows.len(), 9);
    assert!(o.windows.iter().filter(|w| w.advanced).count() == 3);
    assert!(
        run_on(
            &rec,
            &RunSpec {
                source: "network".into(),
                ..RunSpec::default()
            }
        )
        .is_err()
    );
}

#[test]
fn advanced_options_add_floors_cross_spectrum_and_zoom() {
    let rec = inputs(Shake {
        quiet_kg: 0.5,
        ..SHAKE
    });
    let spec = RunSpec {
        method: Method::Welch,
        segment_s: 1.0,
        adc_span: Some(2000.0),
        pre_floor: true,
        cross_signal: Some("kg50".into()),
        zoom_from_hz: Some(35.0),
        zoom_to_hz: Some(39.0),
        zoom_points: 401,
        ..RunSpec::default()
    };
    let d = run_on(&rec, &spec).unwrap();
    let r = &d.result;
    let adc = r.adc_floor.as_ref().unwrap();
    assert!((adc.lsb - 2000.0 / 16_777_216.0).abs() < 1e-9);
    assert!(!r.pre_floor.is_empty());
    let c = r.cross.as_ref().unwrap();
    assert_eq!(c.transfer_unit, "kg/kg");
    assert!(c.coherence.iter().all(|p| (0.0..=1.0).contains(&p[1])));
    assert!(c.threshold > 0.0 && c.threshold < 1.0);
    let z = r.zoom.as_ref().unwrap();
    assert_eq!(z.spectrum.len(), 401);
    let top = z
        .spectrum
        .iter()
        .max_by(|a, b| a[1].total_cmp(&b[1]))
        .unwrap();
    assert!((top[0] - 37.0).abs() < 0.05, "{top:?}");
    // The CSV holds every bin and names its settings in the header.
    let text = custom::csv(&d, "launch.synthetic");
    for key in [
        "# n,",
        "# rate_hz,1000",
        "# fft_size,",
        "# window,Blackman-Harris (4-term)",
        "# detrend,linear",
        "# step_hz,",
        "# resolution_hz,1",
        "# enbw_bins,",
        "# adc_floor,",
        "# cross_signal,kg50",
        "# zoom,",
    ] {
        assert!(text.contains(key), "{key}");
    }
    let rows = text
        .lines()
        .filter(|l| l.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .count();
    assert_eq!(rows, d.estimate.plan.bins + 401);
    assert!(text.contains(
        "freq_hz,amplitude,psd,pre_ignition_amplitude,pre_ignition_psd,coherence,phase_deg,transfer"
    ));
}

#[test]
fn saved_runs_are_kept_with_the_settings_and_removed_by_id() {
    let root = crate::burn_report::tests::temp_root("oscillation-runs");
    let spec = RunSpec {
        label: "Welch 1 s".into(),
        method: Method::Welch,
        ..RunSpec::default()
    };
    let runs = store::add_run(&root, "launch.a", &spec, "administrator", 7).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, "run-1");
    store::write_saved(&root, "launch.a", &Settings::default(), "administrator", 8).unwrap();
    assert_eq!(
        store::runs(&root, "launch.a").len(),
        1,
        "saving settings keeps the runs"
    );
    store::add_run(&root, "launch.a", &RunSpec::default(), "administrator", 9).unwrap();
    assert!(
        store::read_saved(&root, "launch.a").is_some(),
        "saving a run keeps the settings"
    );
    let left = store::remove_run(&root, "launch.a", "run-1")
        .unwrap()
        .unwrap();
    assert_eq!(
        left.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["run-2"]
    );
    assert!(
        store::remove_run(&root, "launch.a", "run-1")
            .unwrap()
            .is_none()
    );
    assert!(store::runs(&root, "launch.b").is_empty());
    let _ = std::fs::remove_dir_all(&root);
}
