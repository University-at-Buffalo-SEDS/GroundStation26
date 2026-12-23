//! The SD + radio merge with synthetic data: a 1 kHz DAQ SD file (format
//! v5, load cell as volts) with dropped writes, decimated radio rows with
//! holes, duplicates, local-clock rows, and a tank PT window neither source
//! covers.
use super::merge::{self, Channel, Sample, Source, VoltsMap};
use super::*;

const T0: i64 = 1_800_000_000_000;

fn window(name: &str) -> Vec<(f64, f64)> {
    include_str!("fixtures/fire_20261116_window.csv")
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
        .filter_map(|l| {
            let mut f = l.split(',');
            let t = f.next()?.parse::<f64>().ok()?;
            (f.next()? == name).then_some(())?;
            Some((t, f.next()?.parse::<f64>().ok()?))
        })
        .collect()
}

fn at(t_s: f64) -> i64 {
    T0 + (t_s * 1000.0).round() as i64
}

fn interp(points: &[(f64, f64)], t: f64) -> f64 {
    let i = points
        .partition_point(|p| p.0 < t)
        .clamp(1, points.len() - 1);
    let (a, b) = (points[i - 1], points[i]);
    if b.0 <= a.0 {
        return a.1;
    }
    a.1 + (b.1 - a.1) * ((t - a.0) / (b.0 - a.0)).clamp(0.0, 1.0)
}

fn in_any(t: f64, spans: &[(f64, f64)]) -> bool {
    spans.iter().any(|(a, b)| t >= *a && t <= *b)
}

/// kg = 5000 kg/V · volts + 2 kg: the station's calibration in this capture.
fn volts_of(kg: f64) -> f64 {
    (kg - 2.0) / 5000.0
}

const TANK_HOLE: (f64, f64) = (-6.63, 2.16);
const RADIO_HOLE: (f64, f64) = (1.0, 1.5);
const SD_DROPS: [(f64, f64); 3] = [(0.30, 0.36), (1.1, 1.4), (3.0, 3.2)];

fn sd_file() -> String {
    let kg1000 = window("kg1000_kg");
    let tank = window("tank_psi");
    let mut out = String::from(
        "timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence\n\
         # seds-sd,format=daq,version=5,board=DAQ,firmware=synthetic,tick_hz=1000,schema=0\n",
    );
    let mut seq = 0;
    for ms in -10500..30500 {
        let t = ms as f64 / 1000.0;
        if !in_any(t, &SD_DROPS) {
            let v = volts_of(interp(&kg1000, t));
            seq += 1;
            out.push_str(&format!(
                "{},{ms},kg1000_p5_v,,0,{v:.9e},{v:.9e},network,,,0,1000000,{seq}\n",
                at(t)
            ));
        }
        if ms % 4 == 0 && !in_any(t, &[TANK_HOLE]) {
            let p = interp(&tank, t);
            out.push_str(&format!(
                "{},{ms},valve_pressure_psi,\"{p:.3}\",0,0,{p:.3},network,,,,,{seq}\n",
                at(t)
            ));
        }
    }
    // Local-clock rows (DAQ without network time) cannot be aligned: never merged,
    // not even inside the tank hole.
    for ms in (-5000..0).step_by(4) {
        out.push_str(&format!(
            "{ms},{ms},valve_pressure_psi,\"999\",0,0,999,local,,,,,0\n"
        ));
    }
    // A lead-up file overlapping the launch file repeats rows.
    let repeat: Vec<String> = out
        .lines()
        .filter(|l| l.contains(",kg1000_p5_v,"))
        .take(200)
        .map(str::to_owned)
        .collect();
    for l in repeat {
        out.push_str(&l);
        out.push('\n');
    }
    out
}

fn inputs_with_sd() -> Inputs {
    let mut inputs = Inputs {
        valve_open_ms: vec![T0],
        ..Default::default()
    };
    for (t, kg) in window("kg1000_kg") {
        if in_any(t, &[RADIO_HOLE]) {
            continue;
        }
        inputs.push_gs(at(t), "KG1000", "DAQ", &[Some(volts_of(kg))]);
        inputs.push_gs(at(t), "LOADCELL_WEIGHT_KG", "DAQ", &[Some(kg)]);
    }
    for (t, kg) in window("kg50_kg") {
        inputs.push_gs(at(t), "LOADCELL_50_WEIGHT_KG", "DAQ", &[Some(kg)]);
    }
    for (t, p) in window("tank_psi") {
        if !in_any(t, &[TANK_HOLE]) {
            inputs.push_gs(at(t), "PRESSURE_TRANSDUCER_CALIBRATED", "VB", &[Some(p)]);
        }
    }
    let dir = crate::recording_export::tests::TestDirectory::new();
    let path = dir.0.join("DAQ_LAUNCH_1_000.CSV");
    std::fs::write(&path, sd_file()).unwrap();
    inputs.merge_daq(merge::read_daq_csv(&path).unwrap());
    inputs
}

fn report() -> BurnReport {
    let meta = Meta {
        id: "synthetic".into(),
        capture_id: None,
        capture_label: "synthetic".into(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    compute(&inputs_with_sd(), meta).unwrap()
}

fn channel<'a>(r: &'a BurnReport, key: &str) -> &'a channels::ChannelRecord {
    r.channels.iter().find(|c| c.channel == key).unwrap()
}

#[test]
fn v5_volts_records_and_over_range_flags_parse_as_the_daq_writes_them() {
    let (c, s) = merge::parse_daq_line(
        "1797196943576,1,kg1000_p5_v,,-53,-3.79085554e-06,-3.79085554e-06,network,21.7,302231,1,1000000,5",
    )
    .unwrap();
    assert_eq!((c, s.source), (Channel::Kg1000, Source::DaqSdVolts));
    assert!((s.value + 3.79085554e-06).abs() < 1e-12);
    let (c, s) =
        merge::parse_daq_line("1,1,kg50_p6_v,,1,2.9e-3,2.9e-3,network,,,1,1000000,1").unwrap();
    assert_eq!((c, s.source), (Channel::Kg50, Source::DaqSdVolts));
    // `value` of a volts record is the over-range flag, never a reading
    let (_, s) =
        merge::parse_daq_line("1,1,kg1000_v,1,8388607,9.9,inf,network,,,1,1000000,1").unwrap();
    assert_eq!(s.value, f64::INFINITY);
    let (_, s) =
        merge::parse_daq_line("1,1,kg1000_p5_v,-1,0,-9.9,-inf,network,,,1,1000000,1").unwrap();
    assert_eq!(s.value, f64::NEG_INFINITY);
    assert!(merge::parse_daq_line("1,1,kg1000_v,7,0,0.1,1,network,,,1,1000000,1").is_none());
    // the tank PT copy keeps its psi `value`
    let (c, s) = merge::parse_daq_line(
        "1,1,valve_pressure_psi,\"4.40219147e+02\",683,683,4.40219147e+02,network,,,,,9",
    )
    .unwrap();
    assert_eq!((c, s.source), (Channel::Tank, Source::DaqSd));
    assert!((s.value - 440.219147).abs() < 1e-6);
}

#[test]
fn the_capture_calibration_is_fitted_only_when_linear() {
    let volts: Vec<(i64, f64)> = (0..100).map(|i| (i, i as f64 * 1e-4)).collect();
    let kg = |f: &dyn Fn(f64) -> f64| -> Vec<Sample> {
        volts
            .iter()
            .map(|(t, v)| Sample {
                t_ms: *t,
                value: f(*v),
                source: Source::GsTelemetry,
            })
            .collect()
    };
    let map = VoltsMap::fit(&volts, &kg(&|v| 231626.2344 * v + 0.435)).unwrap();
    assert!((map.kg_per_v - 231626.2344).abs() < 0.01 && (map.zero_kg - 0.435).abs() < 1e-6);
    assert!(
        VoltsMap::fit(&volts, &kg(&|v| 1e7 * v * v)).is_none(),
        "not linear"
    );
    assert!(
        VoltsMap::fit(&volts[..5], &kg(&|v| v)).is_none(),
        "too few pairs"
    );
}

#[test]
fn the_merge_fills_short_sd_holes_from_radio_and_drops_radio_inside_sd_coverage() {
    let sd: Vec<Sample> = (0..1000)
        .filter(|t| !(400..440).contains(t))
        .map(|t| Sample {
            t_ms: t,
            value: 1.0,
            source: Source::DaqSd,
        })
        .collect();
    let radio: Vec<Sample> = (0..50)
        .map(|i| Sample {
            t_ms: i * 20 + 10,
            value: 2.0,
            source: Source::GsTelemetry,
        })
        .collect();
    let mut twice = sd.clone();
    twice.extend(sd.iter().take(10).copied());
    let out = merge::merge(&twice, &radio);
    let filled: Vec<i64> = out
        .iter()
        .filter(|s| s.source == Source::GsTelemetry)
        .map(|s| s.t_ms)
        .collect();
    assert_eq!(
        filled,
        vec![410, 430],
        "only the 40 ms SD hole takes radio rows"
    );
    assert_eq!(out.len(), sd.len() + 2, "repeated SD rows are kept once");
}

#[test]
fn high_rate_sd_is_primary_and_radio_fills_only_its_holes() {
    let r = report();
    let k = channel(&r, "kg1000");
    assert_eq!(k.primary_source, "daq_sd");
    assert!((k.sample_rate_hz.unwrap() - 1000.0).abs() < 1.0, "{k:?}");
    let sd = k.sources.iter().find(|s| s.source == "daq_sd").unwrap();
    let radio = k
        .sources
        .iter()
        .find(|s| s.source == "daq_telemetry")
        .unwrap();
    assert_eq!((sd.kind.as_str(), radio.kind.as_str()), ("sd", "radio"));
    assert!(
        radio.rows > 0 && radio.rows < 20,
        "radio only in the SD holes: {}",
        radio.rows
    );
    for (a, b) in [(0.30, 0.36), (3.0, 3.2)] {
        assert!(
            k.filled
                .iter()
                .any(|f| f.from_s >= a - 0.03 && f.to_s <= b + 0.03),
            "hole {a}..{b} filled from radio: {:?}",
            k.filled
        );
    }
    // the SD's volts carry the capture's own station calibration
    let csv = r.samples_csv.as_deref().unwrap();
    let mut seen = std::collections::HashSet::new();
    for line in csv.lines().skip(1) {
        let f: Vec<&str> = line.split(',').collect();
        assert!(
            seen.insert((f[0].to_owned(), f[2].to_owned())),
            "duplicate row {line}"
        );
        assert!(
            !line.contains(",999"),
            "local-clock rows never merged: {line}"
        );
    }
    let kg_at_1s = csv
        .lines()
        .find(|l| l.starts_with(&format!("{},", at(2.0))) && l.contains(",kg1000,"))
        .unwrap();
    let want = interp(&window("kg1000_kg"), 2.0);
    let got: f64 = kg_at_1s.split(',').nth(3).unwrap().parse().unwrap();
    assert!((got - want).abs() < 0.01, "{got} vs {want}");
}

#[test]
fn gaps_no_source_covers_are_recorded_and_flag_the_burn() {
    let r = report();
    let tank = channel(&r, "tank");
    // the DAQ copy (250 Hz) has more rows than the 50 Hz radio
    assert_eq!(tank.primary_source, "daq_sd");
    assert!(
        tank.sources
            .iter()
            .any(|s| s.source == "valve_board_telemetry")
    );
    let g = tank
        .gaps
        .iter()
        .max_by(|a, b| a.duration_s.total_cmp(&b.duration_s))
        .unwrap();
    assert!(
        (g.from_s - TANK_HOLE.0).abs() < 0.05 && (g.to_s - TANK_HOLE.1).abs() < 0.05,
        "{g:?}"
    );
    assert!(g.overlaps_burn && tank.gap_overlaps_burn);
    assert!((tank.longest_gap_s - g.duration_s).abs() < 1e-9);
    assert!(
        tank.summary
            .iter()
            .any(|l| l.starts_with("Tank PT not received T-6.6")),
        "{:?}",
        tank.summary
    );
    // SD and radio both missing 1.1..1.4 s on the load cell
    let k = channel(&r, "kg1000");
    assert!(
        k.gaps
            .iter()
            .any(|g| g.from_s < 1.15 && g.to_s > 1.35 && g.overlaps_burn),
        "{:?}",
        k.gaps
    );
    let flag = r
        .quality_flags
        .iter()
        .find(|f| f.code == "data_gap_in_burn")
        .unwrap();
    assert!(
        flag.message.contains("Tank PT not received"),
        "{}",
        flag.message
    );
    // effective rate stated per channel
    assert!(
        tank.effective_rate_hz > 50.0 && tank.effective_rate_hz < 300.0,
        "{tank:?}"
    );
}

#[test]
fn thinned_samples_keep_both_edges_of_a_gap() {
    let mut csv = String::from("t_ms,t_s,channel,value,source\n");
    for t in (0..1000).chain(1500..2000) {
        csv.push_str(&format!("{t},0,kg1000,1,daq_sd\n"));
    }
    let thin = channels::thin_csv(&csv, 100);
    let times: Vec<i64> = thin
        .lines()
        .skip(1)
        .map(|l| l.split(',').next().unwrap().parse().unwrap())
        .collect();
    assert!(times.contains(&999) && times.contains(&1500), "{times:?}");
    assert!(times.len() < 25, "{}", times.len());
}

/// Recomputes one real capture folder's report and fire record with the merge
/// (local evidence only; nothing is committed): `SEDS_RECOMPUTE_CAPTURE`
/// (a capture folder: manifest.json, recording.db, board_sd/) and
/// `SEDS_RECOMPUTE_DATA` (where `fire_archive/` is written).
#[tokio::test]
#[ignore = "needs a real capture folder"]
async fn recompute_a_capture_folder_from_the_environment() {
    let (Ok(folder), Ok(data)) = (
        std::env::var("SEDS_RECOMPUTE_CAPTURE"),
        std::env::var("SEDS_RECOMPUTE_DATA"),
    ) else {
        return;
    };
    let report = store::recompute_folder_in(
        std::path::Path::new(&data),
        std::path::Path::new(&folder),
        None,
    )
    .await
    .unwrap()
    .or_else(|| store::read_report(std::path::Path::new(&folder)))
    .expect("a report");
    println!(
        "status {:?} impulse {:.1} N·s peak {:.1} N burn_end {:.2} s coverage {:?}",
        report.status,
        report.total_impulse_ns,
        report.peak_thrust_n,
        report.burn_end_s,
        report.coverage
    );
    for c in &report.channels {
        println!(
            "{} primary {} rows {} eff {:.1} Hz rate {:?} sources {:?} longest gap {:.3} s filled spans {}",
            c.channel,
            c.primary_source,
            c.rows,
            c.effective_rate_hz,
            c.sample_rate_hz,
            c.sources
                .iter()
                .map(|s| (s.source.clone(), s.rows, s.rate_hz))
                .collect::<Vec<_>>(),
            c.longest_gap_s,
            c.filled_spans
        );
        for line in &c.summary {
            println!("  {line}");
        }
    }
    for f in &report.quality_flags {
        println!("flag {} {}: {}", f.code, f.severity, f.message);
    }
}

#[test]
fn bursty_delivery_is_one_degraded_stretch_not_dozens_of_gaps() {
    // 50 Hz, then 4 s of bursts (3 samples every 400 ms), then 50 Hz again
    let mut series = Vec::new();
    for t in (0..10_000).step_by(20) {
        let bursty = (3_000..7_000).contains(&t);
        if !bursty || t % 400 < 60 {
            series.push(Sample {
                t_ms: T0 - 5_000 + t,
                value: 1.0,
                source: Source::GsTelemetry,
            });
        }
    }
    let c = channels::record(
        Channel::Tank,
        &series,
        T0,
        (T0 - 5_000, T0 + 5_000),
        (T0, T0 + 3_000),
    );
    assert!(c.gaps.len() >= 8, "{:?}", c.gaps);
    assert_eq!(c.degraded.len(), 1, "{:?}", c.degraded);
    let d = &c.degraded[0];
    assert!(
        (d.from_s + 2.0).abs() < 0.01 && (d.to_s - 2.0).abs() < 0.01,
        "{d:?}"
    );
    assert!(d.overlaps_burn && d.received_pct < 25.0, "{d:?}");
    assert_eq!(c.summary.len(), 1, "{:?}", c.summary);
    assert!(
        c.summary[0].starts_with("Tank PT mostly not received T-2.00 s … T+2.00 s"),
        "{}",
        c.summary[0]
    );
}
